//! Consumer task accounting: current allowance percentages and actual balance debits.
//! This contract is deliberately separate from enterprise estimated lifetime credits.

use super::Client;
use super::RequestError;
use super::analytics::AnalyticsReport;
use super::analytics::CREDIT_EVENTS_ROUTE;
use super::analytics::DAILY_USAGE_ROUTE;
use super::chatgpt_turn_cost::THREAD_ESTIMATE_ROUTE;
use super::chatgpt_turn_cost::decode_thread_estimate;
use super::rate_limit_resets::USAGE_ROUTE;
use super::rate_limit_resets::project_rate_limit_capture;
use crate::analytics_models;
use http::Method;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use std::collections::HashSet;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TaskUsageThread {
    pub thread_id: String,
    pub created_at: Option<String>,
    #[serde(default)]
    pub descendant_thread_ids: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskUsageResponse {
    pub data_as_of: Option<String>,
    pub threads: Vec<TaskUsage>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskUsageStatus {
    Available,
    Partial,
    Unavailable,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskUsage {
    pub thread_id: String,
    pub data_status: TaskUsageStatus,
    pub usage_source: String,
    #[serde(flatten)]
    pub amounts: TaskUsageAmounts,
    pub groups: Vec<TaskUsageGroup>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskUsageAmounts {
    #[serde(default, deserialize_with = "percentage")]
    pub five_hour_limit_percent: Option<f64>,
    #[serde(default, deserialize_with = "percentage")]
    pub weekly_limit_percent: Option<f64>,
    pub balance_usage_credits: Option<TaskCredits>,
}

// Flattened Serde fields buffer arbitrary-precision JSON numbers as maps.
// Decode through Number so decimal percentages work with either serde_json configuration.
fn percentage<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    Option::<serde_json::Number>::deserialize(deserializer)?
        .map(|value| {
            value
                .as_f64()
                .filter(|value| value.is_finite())
                .ok_or_else(|| serde::de::Error::custom("Invalid task percentage."))
        })
        .transpose()
}

#[derive(Clone, Debug, Deserialize)]
pub struct TaskUsageGroup {
    pub product_experience: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub speed: Option<String>,
    #[serde(flatten)]
    pub amounts: TaskUsageAmounts,
}

#[derive(Serialize)]
struct TaskUsageQuery<'a> {
    threads: &'a [TaskUsageThread],
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum UsageCaptureMode {
    TaskStream,
    TaskJson,
    ThreadUsageControl,
}

/// Read-only account observations. None of these routes measures historical weekly task cost.
#[derive(Clone, Copy)]
pub enum AccountUsageCapture<'a> {
    Daily {
        start_date: &'a str,
        end_date: &'a str,
    },
    CreditEvents,
    Profile,
    ThreadEstimate {
        thread_id: &'a str,
        turn_id: &'a str,
    },
    RateLimits {
        pricing_chooser: bool,
    },
}

#[derive(Serialize)]
pub struct UsageCaptureDiagnostics {
    endpoint: String,
    request_id: Option<String>,
    transport: &'static str,
    observation_kind: &'static str,
    failure_stage: Option<&'static str>,
    error_body: Option<UsageErrorDetail>,
}

#[derive(Serialize)]
struct UsageErrorDetail {
    kind: &'static str,
    bytes: Option<usize>,
    provider_code: Option<&'static str>,
    provider_type: Option<&'static str>,
    message_class: Option<&'static str>,
}

impl Client {
    fn task_usage_json_request(
        &self,
        url: &str,
        threads: &[TaskUsageThread],
    ) -> Result<codex_http_client::RouteAwareRequestBuilder, RequestError> {
        Ok(self.request(Method::POST, url)
            .headers(self.headers()?)
            .json(&TaskUsageQuery { threads }))
    }

    /// Queries disjoint tasks, including legacy descendants, without selecting a comparison plan.
    pub async fn get_task_usage(
        &self,
        threads: &[TaskUsageThread],
    ) -> Result<TaskUsageResponse, RequestError> {
        let url = self.task_usage_url(threads)?;
        let request = self.task_usage_json_request(url.as_str(), threads)?;
        let (body, _) = self.exec_request_detailed(request, "POST", url.as_str()).await?;
        decode_task_usage(threads, &body)
    }

    /// Read one bounded HTTP observation using the no-redirect, no-retry diagnostics client.
    /// The control can confirm thread lookup but never returns an allowance amount.
    pub async fn capture_task_usage(
        &self,
        threads: &[TaskUsageThread],
        mode: UsageCaptureMode,
    ) -> Result<(Option<http::StatusCode>, Option<serde_json::Value>, UsageCaptureDiagnostics), RequestError> {
        const MAX_QUERY_BYTES: usize = 1024 * 1024;
        const MAX_HTTP_TIME: std::time::Duration = std::time::Duration::from_secs(15);
        let control = mode == UsageCaptureMode::ThreadUsageControl;
        let url = self.task_usage_url(threads)?;
        let url = if control {
            if threads.len() != 1 || !threads[0].descendant_thread_ids.is_empty() {
                return Err(anyhow::anyhow!(
                    "The thread-usage control requires exactly one root without descendants."
                ).into());
            }
            self.route_url("usage/thread_usage/query")?
        } else {
            url
        };
        let body = serde_json::to_vec(&TaskUsageQuery { threads })
            .map_err(|_| anyhow::anyhow!("Could not encode the task usage request."))?;
        if body.len() > MAX_QUERY_BYTES {
            return Err(anyhow::anyhow!("Task usage request exceeds 1 MiB.").into());
        }
        let route = if control { "/usage/thread_usage/query" } else { "/usage/thread_usage/query_v2" };
        let diagnostics = UsageCaptureDiagnostics {
            endpoint: capture_endpoint(&url, route),
            request_id: None,
            transport: if mode == UsageCaptureMode::TaskStream { "stream" } else { "json" },
            observation_kind: if control { "thread_usage_control" } else { "task_usage" },
            failure_stage: None,
            error_body: None,
        };
        let request = match mode {
            UsageCaptureMode::TaskStream => {
                // One frame of exactly the same JSON, with a known length.
                let len = body.len();
                let body = futures::stream::once(std::future::ready(Ok::<_, std::convert::Infallible>(body)));
                self.request(Method::POST, url.as_str())
                    .headers(self.headers()?)
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .header(http::header::CONTENT_LENGTH, len.to_string())
                    .body_stream(body)
            }
            UsageCaptureMode::TaskJson => self.task_usage_json_request(url.as_str(), threads)?,
            UsageCaptureMode::ThreadUsageControl => self.request(Method::POST, url.as_str())
                .headers(self.headers()?)
                .json(&super::thread_usage::ThreadUsageQueryRequest {
                    thread_ids: &[threads[0].thread_id.as_str()],
                }),
        }.redirect_filter(|_| false)
            .timeout(self.request_timeout.unwrap_or(MAX_HTTP_TIME).min(MAX_HTTP_TIME));
        self.capture_usage_response(request, diagnostics, |body| {
            if control {
                let requested = HashSet::from([threads[0].thread_id.as_str()]);
                let rows = super::thread_usage::decode_thread_usage(body, &requested)
                    .map_err(|_| "response_validation")?;
                Ok(serde_json::json!({
                    "requested_thread_returned": !rows.is_empty(),
                    "weekly_allowance_measurement": false,
                }))
            } else {
                decode_task_usage(threads, body).map_err(|_| "response_validation")?;
                project_task_usage(body).ok_or("response_projection")
            }
        }).await
    }

    /// Read the existing history route once, without assigning account totals to tasks.
    pub async fn capture_plan_limit_history(
        &self,
    ) -> Result<(Option<http::StatusCode>, Option<serde_json::Value>, UsageCaptureDiagnostics), RequestError> {
        let url = self.plan_limit_history_url()?;
        let request = self.request(Method::GET, url.as_str()).headers(self.headers()?)
            .redirect_filter(|_| false).timeout(std::time::Duration::from_secs(15));
        let diagnostics = UsageCaptureDiagnostics {
            endpoint: capture_endpoint(&url, "/usage/plan_limit_history"),
            request_id: None, transport: "get", observation_kind: "plan_limit_history",
            failure_stage: None, error_body: None,
        };
        self.capture_usage_response(request, diagnostics, |body| {
            let history = super::plan_history::decode_plan_limit_history(body)
                .map_err(|_| "response_validation")?;
            Ok(project_history(history))
        }).await
    }

    /// Read one bounded account observation. Use `Client::new_for_usage_diagnostics`
    /// to disable protocol retries and transport logging as well as redirects.
    pub async fn capture_account_usage(
        &self,
        probe: AccountUsageCapture<'_>,
    ) -> Result<(Option<http::StatusCode>, Option<Value>, UsageCaptureDiagnostics), RequestError> {
        const MAX_HTTP_TIME: std::time::Duration = std::time::Duration::from_secs(15);
        let (url, route, observation_kind) = match probe {
            AccountUsageCapture::Daily { start_date, end_date } => {
                if !valid_usage_date(start_date) || !valid_usage_date(end_date) || start_date > end_date {
                    return Err(anyhow::anyhow!("Expected ordered UTC dates (YYYY-MM-DD).").into());
                }
                (
                    self.account_analytics_url(AnalyticsReport::Usage, start_date, end_date)?,
                    DAILY_USAGE_ROUTE,
                    "daily_token_usage_breakdown",
                )
            }
            AccountUsageCapture::CreditEvents => (
                self.account_analytics_url(AnalyticsReport::Credits, "", "")?,
                CREDIT_EVENTS_ROUTE,
                "credit_usage_events",
            ),
            AccountUsageCapture::Profile => (
                self.route_url("profiles/me")?,
                "profiles/me",
                "profile",
            ),
            AccountUsageCapture::ThreadEstimate { thread_id, turn_id } => {
                if [thread_id, turn_id].iter().any(|id| id.trim().is_empty() || id.len() > 512) {
                    return Err(anyhow::anyhow!("Expected one thread ID and one turn ID.").into());
                }
                (
                    self.route_url(THREAD_ESTIMATE_ROUTE)?,
                    THREAD_ESTIMATE_ROUTE,
                    "thread_estimate",
                )
            }
            AccountUsageCapture::RateLimits { .. } => (
                self.route_url(USAGE_ROUTE)?,
                USAGE_ROUTE,
                "rate_limits",
            ),
        };
        let (request, transport) = match probe {
            AccountUsageCapture::ThreadEstimate { thread_id, turn_id } => (
                self.capture_thread_estimate_request(url.as_str(), thread_id, turn_id)?,
                "json",
            ),
            _ => {
                let mut request = self.request(Method::GET, url.as_str()).headers(self.headers()?);
                if matches!(probe, AccountUsageCapture::RateLimits { pricing_chooser: true }) {
                    request = request.header("x-openai-codex-pricing-chooser", "1");
                }
                (request, "get")
            }
        };
        let request = request
            .redirect_filter(|_| false)
            .timeout(self.request_timeout.unwrap_or(MAX_HTTP_TIME).min(MAX_HTTP_TIME));
        let diagnostics = UsageCaptureDiagnostics {
            endpoint: capture_endpoint(&url, &format!("/{route}")),
            request_id: None,
            transport,
            observation_kind,
            failure_stage: None,
            error_body: None,
        };
        self.capture_usage_response(request, diagnostics, |body| match probe {
            AccountUsageCapture::Daily { start_date, end_date } => {
                project_daily_usage(body, start_date, end_date)
            }
            AccountUsageCapture::CreditEvents => project_credit_events(body),
            AccountUsageCapture::Profile => project_profile(body),
            AccountUsageCapture::ThreadEstimate { thread_id, turn_id } => {
                project_thread_estimate(body, thread_id, turn_id)
            }
            AccountUsageCapture::RateLimits { pricing_chooser } => {
                project_rate_limit_capture(body, pricing_chooser)
            }
        })
        .await
    }

    async fn capture_usage_response(
        &self,
        request: codex_http_client::RouteAwareRequestBuilder,
        mut diagnostics: UsageCaptureDiagnostics,
        project: impl FnOnce(&str) -> Result<serde_json::Value, &'static str>,
    ) -> Result<(Option<http::StatusCode>, Option<serde_json::Value>, UsageCaptureDiagnostics), RequestError> {
        const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
        const MAX_ERROR_BYTES: usize = 16 * 1024;
        let Ok(response) = codex_http_client::with_dispatch_guard(
            self.auth_provider.dispatch_guard(), request.send(),
        ).await else {
            diagnostics.failure_stage = Some("send");
            return Ok((None, None, diagnostics));
        };
        let status = response.status();
        diagnostics.request_id = provider_request_id(response.headers());
        if !status.is_success() {
            diagnostics.failure_stage = Some("http_status");
            diagnostics.error_body = Some(match codex_http_client::collect_response_body(
                response.bytes_stream(), MAX_ERROR_BYTES,
            ).await {
                Ok(bytes) => classify_usage_error(&bytes),
                Err(codex_http_client::TransportError::ResponseTooLarge { .. }) => error_detail("too_large", None),
                Err(_) => error_detail("unavailable", None),
            });
            return Ok((Some(status), None, diagnostics));
        }
        let projection = async {
            let bytes = codex_http_client::collect_response_body(response.bytes_stream(), MAX_RESPONSE_BYTES)
                .await
                .map_err(|error| match error {
                    codex_http_client::TransportError::ResponseTooLarge { .. } => "response_too_large",
                    _ => "response_collection",
                })?;
            let body = std::str::from_utf8(&bytes).map_err(|_| "response_utf8")?;
            project(body)
        }.await;
        match projection {
            Ok(value) => Ok((Some(status), Some(value), diagnostics)),
            Err(stage) => {
                diagnostics.failure_stage = Some(stage);
                Ok((Some(status), None, diagnostics))
            }
        }
    }

    fn task_usage_url(&self, threads: &[TaskUsageThread]) -> Result<url::Url, RequestError> {
        let mut ids = HashSet::new();
        if threads.is_empty()
            || threads.len() > 100
            || threads.iter().any(|thread| {
                std::iter::once(&thread.thread_id)
                    .chain(&thread.descendant_thread_ids)
                    .any(|id| {
                        id.trim().is_empty()
                            || id.len() > 512
                            || !ids.insert(id.as_str())
                            || ids.len() > 1_000
                    })
            })
        {
            return Err(RequestError::Other(anyhow::anyhow!(
                "Expected at most 100 disjoint tasks and 1,000 thread IDs."
            )));
        }
        Ok(self.route_url("usage/thread_usage/query_v2")?)
    }
}

fn decode_task_usage(
    threads: &[TaskUsageThread],
    body: &str,
) -> Result<TaskUsageResponse, RequestError> {
    let response: TaskUsageResponse = serde_json::from_str(body)
        .map_err(|_| RequestError::Other(anyhow::anyhow!("Invalid task usage response.")))?;
    let roots: HashSet<_> = threads
        .iter()
        .map(|thread| thread.thread_id.as_str())
        .collect();
    let mut seen = HashSet::new();
    if response.threads.iter().any(|thread| {
        !roots.contains(thread.thread_id.as_str())
            || !seen.insert(&thread.thread_id)
            || std::iter::once(&thread.amounts)
                .chain(thread.groups.iter().map(|group| &group.amounts))
                .any(|amounts| {
                    [
                        amounts.five_hour_limit_percent,
                        amounts.weekly_limit_percent,
                    ]
                    .into_iter()
                    .flatten()
                    .any(|value| !value.is_finite())
                })
    }) {
        return Err(RequestError::Other(anyhow::anyhow!(
            "Invalid task usage response."
        )));
    }
    Ok(response)
}

// Called after typed validation to retain omitted vs null and original amounts.
fn project_task_usage(body: &str) -> Option<serde_json::Value> {
    let mut raw: serde_json::Value = serde_json::from_str(body).ok()?;
    let root = raw.as_object_mut()?;
    root.retain(|key, _| matches!(key.as_str(), "data_as_of" | "threads"));
    for thread in root.get_mut("threads")?.as_array_mut()? {
        let thread = thread.as_object_mut()?;
        thread.retain(|key, _| {
            matches!(
                key.as_str(),
                "thread_id" | "data_status" | "usage_source" | "groups"
            ) || is_amount_field(key)
        });
        for group in thread.get_mut("groups")?.as_array_mut()? {
            group.as_object_mut()?.retain(|key, _| {
                matches!(
                    key.as_str(),
                    "product_experience" | "model" | "reasoning_effort" | "speed"
                ) || is_amount_field(key)
            });
        }
    }
    Some(raw)
}

// Only the known route and namespace are eligible for export. Unknown configured
// prefixes may contain account-specific path segments; do not echo them.
fn capture_endpoint(url: &url::Url, route: &str) -> String {
    let known = [format!("/backend-api/wham{route}"), format!("/wham{route}"), format!("/api/codex{route}")];
    let path = url.path();
    let origin = url.origin().ascii_serialization();
    if known.iter().any(|candidate| path == candidate) {
        format!("{origin}{path}")
    } else {
        let suffix = known.iter().find(|candidate| path.ends_with(candidate.as_str())).map_or(route, String::as_str);
        format!("{origin}/<redacted-prefix>{suffix}")
    }
}

// Calendar dates are UTC reporting coordinates, not local wall-clock labels.
fn valid_usage_date(value: &str) -> bool {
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
pub(super) fn safe_usage_label(value: &str) -> Option<&str> {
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

fn project_daily_usage(body: &str, start_date: &str, end_date: &str) -> Result<Value, &'static str> {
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

fn project_credit_events(body: &str) -> Result<Value, &'static str> {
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

fn project_profile(body: &str) -> Result<Value, &'static str> {
    let profile: super::profile::AccountProfile =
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

fn project_thread_estimate(body: &str, thread_id: &str, turn_id: &str) -> Result<Value, &'static str> {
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

fn project_history(history: super::plan_history::PlanLimitHistory) -> serde_json::Value {
    use super::plan_history::PlanLimitDimension;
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
            "window_minutes": period.window_minutes, "plan_type": period.plan_type,
            "starts_at": period.starts_at, "ends_at": period.ends_at,
            "accounting_complete": period.accounting_complete,
            "used_basis_points": period.used_basis_points, "breakdowns": breakdowns,
        })
    }).collect();
    json!({
        "requested_days": 7,
        "data_as_of": history.data_as_of, "coverage_start": history.coverage_start,
        "coverage_complete": history.coverage_complete, "approximate": history.approximate,
        "boundary_tolerance_seconds": history.boundary_tolerance_seconds,
        "periods": periods,
    })
}

fn provider_request_id(headers: &http::HeaderMap) -> Option<String> {
    ["x-request-id", "openai-request-id", "x-openai-request-id"]
        .into_iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .find(|id| {
            let token = id.strip_prefix("req_").unwrap_or(id);
            (16..=64).contains(&token.len())
                && token.bytes().filter(|byte| byte.is_ascii_hexdigit()).count() >= 16
                && token.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        })
        .map(str::to_owned)
}

fn error_detail(kind: &'static str, bytes: Option<usize>) -> UsageErrorDetail {
    UsageErrorDetail { kind, bytes, provider_code: None, provider_type: None, message_class: None }
}

// Never echo an arbitrary code, message, header, HTML, or body. Even provider
// diagnostics can contain credentials, identifiers, or reflected request data.
fn classify_usage_error(bytes: &[u8]) -> UsageErrorDetail {
    let length = Some(bytes.len());
    let Ok(text) = std::str::from_utf8(bytes) else { return error_detail("not_utf8", length) };
    if text.trim().is_empty() { return error_detail("empty", length); }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return error_detail(if text.trim_start().starts_with('<') { "html_or_markup" } else { "text" }, length);
    };
    let error = value.get("error").unwrap_or(&value);
    let code = error.get("code").and_then(serde_json::Value::as_str);
    let ty = error.get("type").and_then(serde_json::Value::as_str);
    let message = error.get("message").and_then(serde_json::Value::as_str)
        .or_else(|| error.as_str()).or_else(|| value.get("detail").and_then(serde_json::Value::as_str));
    let known = |input| [
        "not_found", "route_not_found", "thread_not_found", "resource_not_found",
        "account_not_found", "unsupported_plan", "feature_not_available", "endpoint_not_found",
        "invalid_request_error", "invalid_request", "permission_denied", "forbidden",
        "unauthorized", "authentication_error", "rate_limit_exceeded",
    ].into_iter().find(|candidate| Some(*candidate) == input);
    let message_class = message.and_then(|text| {
        let prefix = text.to_ascii_lowercase();
        [
            ("thread not found", "mentions_missing_thread"),
            ("no route", "mentions_missing_route"),
            ("route not found", "mentions_missing_route"),
            ("not available for", "mentions_unavailable_capability"),
            ("not found", "generic_not_found"),
        ].into_iter().find_map(|(snippet, class)| prefix.contains(snippet).then_some(class))
    });
    UsageErrorDetail {
        provider_code: known(code), provider_type: known(ty), message_class,
        ..error_detail("json", length)
    }
}

fn is_amount_field(key: &str) -> bool {
    matches!(
        key,
        "five_hour_limit_percent" | "weekly_limit_percent" | "balance_usage_credits"
    )
}

/// Decimal strings retain all backend digits for both rendering and sorting.
#[derive(Clone, Debug, Eq)]
pub struct TaskCredits(String);

impl TaskCredits {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parts(&self) -> (i64, &str) {
        let (mantissa, exponent) = self.0.split_once(['e', 'E']).unwrap_or((&self.0, "0"));
        let unsigned = mantissa.trim_start_matches(['-', '+']);
        let Some(first_nonzero) = unsigned.bytes().position(|byte| matches!(byte, b'1'..=b'9'))
        else {
            return (0, "");
        };
        let fraction = unsigned
            .split_once('.')
            .map_or(/*default*/ 0, |(_, fraction)| fraction.len());
        let digits = &unsigned[first_nonzero..];
        let significant_len = digits.len() - usize::from(digits.contains('.'));
        let power =
            exponent.parse::<i64>().unwrap_or_default() - fraction as i64 + significant_len as i64;
        (power, digits)
    }
}

impl<'de> Deserialize<'de> for TaskCredits {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let mantissa = value
            .split(['e', 'E'])
            .next()
            .unwrap_or_default()
            .trim_start_matches(['-', '+']);
        let exponent = value
            .split_once(['e', 'E'])
            .map_or("0", |(_, exponent)| exponent);
        if value.len() > 128
            || mantissa.is_empty()
            || !mantissa.chars().any(|ch| ch.is_ascii_digit())
            || !mantissa.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
            || value.parse::<f64>().is_err()
            || exponent.parse::<i32>().is_err()
        {
            return Err(serde::de::Error::custom("Invalid decimal credits."));
        }
        Ok(Self(value))
    }
}

impl Ord for TaskCredits {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // Zero's exponent and minus sign do not affect its value. Opposite
        // canonical signs decide ordering without allocating normalized digits.
        let negative = |value: &str| value.starts_with('-')
            && value.split(['e', 'E']).next().unwrap_or_default()
                .bytes().any(|byte| matches!(byte, b'1'..=b'9'));
        let is_negative = negative(&self.0);
        let sign = negative(&other.0).cmp(&is_negative);
        if !sign.is_eq() {
            return sign;
        }
        let (power, digits) = self.parts();
        let (other_power, other_digits) = other.parts();
        let magnitude = match (digits.is_empty(), other_digits.is_empty()) {
            (true, true) => std::cmp::Ordering::Equal,
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (false, false) => power.cmp(&other_power).then_with(|| {
                let width = digits.len().max(other_digits.len());
                digits
                    .bytes()
                    .filter(|&byte| byte != b'.')
                    .chain(std::iter::repeat(b'0'))
                    .take(width)
                    .cmp(
                        other_digits
                            .bytes()
                            .filter(|&byte| byte != b'.')
                            .chain(std::iter::repeat(b'0'))
                            .take(width),
                    )
            }),
        };
        if is_negative {
            magnitude.reverse()
        } else {
            magnitude
        }
    }
}
impl PartialOrd for TaskCredits {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl PartialEq for TaskCredits {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

