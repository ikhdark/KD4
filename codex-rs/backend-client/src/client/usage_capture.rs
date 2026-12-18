//! Bounded usage diagnostics across task, history, and account endpoints.

mod projection;

use super::Client;
use super::RequestError;
use super::analytics::AnalyticsReport;
use super::analytics::CREDIT_EVENTS_ROUTE;
use super::analytics::DAILY_USAGE_ROUTE;
use super::chatgpt_turn_cost::THREAD_ESTIMATE_ROUTE;
use super::rate_limits::USAGE_ROUTE;
use super::task_usage::TaskUsageQuery;
use super::task_usage::TaskUsageThread;
use super::task_usage::decode_task_usage;
use http::Method;
use projection::project_credit_events;
use projection::project_daily_usage;
use projection::project_history;
use projection::project_profile;
use projection::project_rate_limit_capture;
use projection::project_task_usage;
use projection::project_thread_estimate;
use projection::valid_usage_date;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;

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

fn provider_request_id(headers: &http::HeaderMap) -> Option<String> {
    ["x-request-id", "openai-request-id", "x-openai-request-id"]
        .into_iter()
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .find(|id| {
            let token = id.strip_prefix("req_").unwrap_or(id);
            (16..=64).contains(&token.len())
                && token.bytes().filter(u8::is_ascii_hexdigit).count() >= 16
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
