//! Project only permitted usage fields, retaining missing values and wire precision.

use crate::analytics_models;
use crate::client::chatgpt_turn_cost::decode_thread_estimate;
use crate::client::plan_history;
use crate::client::profile;
use crate::client::task_usage::TaskCredits;
use serde_json::Value;
use serde_json::json;

// Called after typed validation to retain omitted vs null and original amounts.
pub(super) fn project_task_usage(body: &str) -> Option<serde_json::Value> {
    let mut raw: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = raw.as_object_mut()?;
    root.retain(|key, _| matches!(key.as_str(), "data_as_of" | "threads"));
    retain_date_field(root, "data_as_of");
    for thread in root.get_mut("threads")?.as_array_mut()? {
        let thread = thread.as_object_mut()?;
        thread.retain(|key, _| {
            matches!(
                key.as_str(),
                "thread_id" | "data_status" | "usage_source" | "groups"
            ) || is_amount_field(key)
        });
        retain_label_fields(thread, &["usage_source"]);
        const GROUP_LABELS: &[&str] = &["product_experience", "model", "reasoning_effort", "speed"];
        for group in thread.get_mut("groups")?.as_array_mut()? {
            let group = group.as_object_mut()?;
            group.retain(|key, _| GROUP_LABELS.contains(&key.as_str()) || is_amount_field(key));
            retain_label_fields(group, GROUP_LABELS);
        }
    }
    Some(raw)
}

fn is_amount_field(key: &str) -> bool {
    matches!(
        key,
        "five_hour_limit_percent" | "weekly_limit_percent" | "balance_usage_credits"
    )
}

// Calendar dates are UTC reporting coordinates, not local wall-clock labels.
pub(super) fn valid_usage_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit())
    {
        return false;
    }
    let year = value[..4].parse::<u16>().unwrap_or_default();
    let month = value[5..7].parse::<u8>().unwrap_or_default();
    let day = value[8..].parse::<u8>().unwrap_or_default();
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) => 29,
        2 => 28,
        _ => return false,
    };
    year != 0 && (1..=days).contains(&day)
}

fn safe_usage_date_or_time(value: &str) -> bool {
    if valid_usage_date(value) {
        return true;
    }
    let Some((date, time)) = value.split_once('T') else {
        return false;
    };
    let (clock, offset) = if let Some(clock) = time.strip_suffix('Z') {
        (clock, None)
    } else if let Some((index, _)) = time.char_indices().find(|(_, ch)| matches!(ch, '+' | '-')) {
        (&time[..index], Some(&time[index + 1..]))
    } else {
        return false;
    };
    let (hms, fraction) = clock.split_once('.').map_or((clock, None), |(hms, fraction)| {
        (hms, Some(fraction))
    });
    let valid_part = |part: &str| part.len() == 2 && part.bytes().all(|b| b.is_ascii_digit());
    valid_usage_date(date)
        && hms.split(':').count() == 3
        && hms.split(':').all(valid_part)
        && fraction.is_none_or(|f| (1..=18).contains(&f.len()) && f.bytes().all(|b| b.is_ascii_digit()))
        && offset.is_none_or(|o| o.split_once(':').is_some_and(|(h, m)| valid_part(h) && valid_part(m)))
}

// Only bounded provider dimension slugs; do not publish arbitrary strings or
// opaque identifiers that an additive response could place in a dynamic map.
fn safe_usage_label(value: &str) -> Option<&str> {
    if !(1..=64).contains(&value.len())
        || !value.as_bytes()[0].is_ascii_alphanumeric()
        || !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    let lower = value.to_ascii_lowercase();
    if [
        "sk-", "sk_", "sess-", "sess_", "session_", "org-", "org_", "acct_", "account_",
        "user_", "thread_", "turn_", "resp_", "req_", "token_", "bearer_", "eyj",
    ]
    .iter()
    .any(|prefix| lower.starts_with(*prefix))
        || (value.len() >= 16 && value.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
    {
        return None;
    }
    Some(value)
}

fn restrict_label(value: &mut Value) {
    if !value.is_null() && value.as_str().and_then(safe_usage_label).is_none() {
        *value = Value::Null;
    }
}

fn retain_label_fields(object: &mut serde_json::Map<String, Value>, fields: &[&str]) {
    for field in fields {
        if let Some(value) = object.get_mut(*field) {
            restrict_label(value);
        }
    }
}

fn retain_date_field(object: &mut serde_json::Map<String, Value>, key: &str) {
    if let Some(value) = object.get_mut(key)
        && !value.is_null()
        && !value.as_str().is_some_and(safe_usage_date_or_time)
    {
        *value = Value::Null;
    }
}

fn retain_surface_keys(value: &mut Value) {
    if let Some(values) = value.as_object_mut() {
        values.retain(|key, _| safe_usage_label(key).is_some());
    }
}

pub(super) fn project_daily_usage(
    body: &str,
    start_date: &str,
    end_date: &str,
) -> Result<Value, &'static str> {
    // Validate the consumer contract first, then project the validated wire payload
    // to preserve original credited precision and missing versus explicit null.
    serde_json::from_str::<analytics_models::DailyProductSurfaceUsageResponse>(body)
        .map_err(|_| "response_validation")?;
    let mut value: Value = serde_json::from_str(body).map_err(|_| "response_projection")?;
    let root = value.as_object_mut().ok_or("response_projection")?;
    root.retain(|key, _| {
        matches!(key.as_str(), "data" | "units" | "data_freshness_ts" | "group_by" | "breakdown_by")
    });
    retain_label_fields(root, &["units", "group_by"]);
    retain_date_field(root, "data_freshness_ts");
    if let Some(dimensions) = root.get_mut("breakdown_by").and_then(Value::as_array_mut) {
        dimensions.iter_mut().for_each(restrict_label);
    }

    let rows = root.get_mut("data").and_then(Value::as_array_mut).ok_or("response_projection")?;
    for row in rows.iter_mut() {
        let row = row.as_object_mut().ok_or("response_projection")?;
        row.retain(|key, _| {
            matches!(key.as_str(), "date" | "product_surface_usage_values" | "premium_usage_values" | "models" | "groups" | "attribution")
        });
        retain_date_field(row, "date");
        if let Some(value) = row.get_mut("product_surface_usage_values") {
            retain_surface_keys(value);
        }
        if let Some(premium) = row.get_mut("premium_usage_values").and_then(Value::as_object_mut) {
            premium.retain(|key, _| matches!(key.as_str(),
                "total_usage_credits" | "credit_usage_credits"
                | "uncached_text_input_tokens_by_surface" | "cached_text_input_tokens_by_surface"
                | "text_output_tokens_by_surface" | "text_total_tokens_by_surface"
                | "total_tokens_by_surface"));
            premium.values_mut().for_each(retain_surface_keys);
        }
        for category in ["models", "groups", "attribution"] {
            let Some(groups) = row.get_mut(category).and_then(Value::as_array_mut) else {
                continue;
            };
            for group in groups {
                let group = group.as_object_mut().ok_or("response_projection")?;
                let labels: &[&str] = match category {
                    "models" => &["model", "speed"],
                    "attribution" => &["thread_source", "turn_trigger", "model", "surface"],
                    _ => &[],
                };
                group.retain(|key, _| match (category, key.as_str()) {
                    (_, key) if labels.contains(&key) => true,
                    ("attribution", "value") => true,
                    ("groups", "dimensions" | "is_other") | ("models", "cost_usd") => true,
                    ("models" | "groups",
                        "credits" | "on_demand_credits" | "uncached_text_input_tokens"
                        | "cached_text_input_tokens" | "text_output_tokens" | "text_total_tokens"
                        | "total_tokens") => true,
                    _ => false,
                });
                retain_label_fields(group, labels);
                if let Some(usd) = group.get_mut("cost_usd")
                    && !usd.is_null()
                    && serde_json::from_value::<TaskCredits>(usd.clone()).is_err()
                {
                    *usd = Value::Null;
                }
                if let Some(dimensions) = group.get_mut("dimensions").and_then(Value::as_object_mut) {
                    dimensions.retain(|key, _| matches!(key.as_str(),
                        "model" | "speed" | "surface" | "product_surface" | "day" | "date"
                        | "thread_source" | "turn_trigger" | "reasoning_effort" | "product_experience"));
                    for (key, value) in dimensions {
                        if matches!(key.as_str(), "day" | "date") {
                            if !value.as_str().is_some_and(safe_usage_date_or_time) {
                                *value = Value::Null;
                            }
                        } else {
                            restrict_label(value);
                        }
                    }
                }
            }
        }
    }
    let count = rows.len();
    root.insert("reported_rows".into(), json!(count));
    root.insert("requested_start_date".into(), json!(start_date));
    root.insert("requested_end_date".into(), json!(end_date));
    Ok(value)
}

pub(super) fn project_credit_events(body: &str) -> Result<Value, &'static str> {
    let typed: analytics_models::CreditUsageEventsResponse =
        serde_json::from_str(body).map_err(|_| "response_validation")?;
    let raw: Value = serde_json::from_str(body).map_err(|_| "response_projection")?;
    let rows = raw.get("data").and_then(Value::as_array).ok_or("response_projection")?;
    // These are balance event rows, not a daily-range result or a weekly limit denominator.
    // Report identifier presence, not the identifier or a claim of event uniqueness.
    let events = typed.data.iter().zip(rows).map(|(event, row)| {
        json!({
            "date": safe_usage_date_or_time(&event.date).then_some(event.date.as_str()),
            "product_surface": safe_usage_label(&event.product_surface),
            "credit_amount": row.get("credit_amount"),
            "usage_id_present": event.usage_id.as_ref().is_some_and(|id| !id.is_empty()),
        })
    }).collect::<Vec<_>>();
    Ok(json!({"reported_rows": events.len(), "data": events}))
}

pub(super) fn project_profile(body: &str) -> Result<Value, &'static str> {
    let profile: profile::AccountProfile =
        serde_json::from_str(body).map_err(|_| "response_validation")?;
    let stats_as_of = profile.metadata.and_then(|metadata| metadata.stats_as_of)
        .filter(|value| safe_usage_date_or_time(value));
    let daily_usage_buckets = profile.stats.tokens.daily_usage_buckets.map(|buckets| {
        buckets.into_iter().map(|bucket| {
            json!({
                "start_date": safe_usage_date_or_time(&bucket.start_date)
                    .then_some(bucket.start_date.as_str()),
                "tokens": bucket.tokens,
            })
        }).collect::<Vec<_>>()
    });
    Ok(json!({"stats_as_of": stats_as_of, "daily_usage_buckets": daily_usage_buckets}))
}

pub(super) fn project_thread_estimate(
    body: &str,
    thread_id: &str,
    turn_id: &str,
) -> Result<Value, &'static str> {
    let thread = decode_thread_estimate(body, thread_id, turn_id)?;
    let turn = thread.as_ref().and_then(|thread| thread.turns.first());
    Ok(json!({
        "requested_thread_returned": thread.is_some(),
        "requested_turn_returned": turn.is_some(),
        "model": turn.and_then(|turn| turn.model.as_deref()).and_then(safe_usage_label),
        "estimated_usage_usd_micros": turn.and_then(|turn| turn.estimated_usage_usd_micros),
        "settled_response_count": turn.and_then(|turn| turn.settled_response_ids.as_ref()).map(Vec::len),
        "weekly_allowance_measurement": false,
    }))
}

pub(super) fn project_history(history: plan_history::PlanLimitHistory) -> serde_json::Value {
    use plan_history::PlanLimitDimension;
    use serde_json::json;

    let periods: Vec<_> = history.periods.into_iter().map(|period| {
        let breakdowns = period.breakdowns.map(|breakdowns| breakdowns.into_iter().map(|b| {
            json!({
                "dimension": match b.dimension {
                    PlanLimitDimension::ThreadSource => "thread_source",
                    PlanLimitDimension::TurnTrigger => "turn_trigger",
                    PlanLimitDimension::Model => "model",
                    PlanLimitDimension::Surface => "surface",
                    PlanLimitDimension::Unknown => "unknown",
                },
                "reported_rows": b.rows.len(),
                "rows": b.rows.iter().map(|row| json!({
                    "key": (b.dimension != PlanLimitDimension::Unknown)
                        .then_some(row.key.as_str()).and_then(safe_usage_label),
                    "basis_points": row.basis_points,
                })).collect::<Vec<_>>(),
            })
        }).collect::<Vec<_>>());
        json!({
            "window_minutes": period.window_minutes,
            "plan_type": safe_usage_label(&period.plan_type),
            "starts_at": safe_usage_date_or_time(&period.starts_at).then_some(&period.starts_at),
            "ends_at": safe_usage_date_or_time(&period.ends_at).then_some(&period.ends_at),
            "accounting_complete": period.accounting_complete,
            "used_basis_points": period.used_basis_points, "breakdowns": breakdowns,
        })
    }).collect();
    json!({
        "requested_days": 7,
        "data_as_of": history.data_as_of.as_deref().filter(|value| safe_usage_date_or_time(value)),
        "coverage_start": history.coverage_start.as_deref().filter(|value| safe_usage_date_or_time(value)),
        "coverage_complete": history.coverage_complete, "approximate": history.approximate,
        "boundary_tolerance_seconds": history.boundary_tolerance_seconds,
        "periods": periods,
    })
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
        && safe_usage_label(key).is_some())
}
