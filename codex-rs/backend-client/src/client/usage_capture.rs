//! Bounded usage diagnostics across task, history, and account endpoints.

mod projection;

use super::Client;
use super::RequestError;
use super::chatgpt_turn_cost::THREAD_ESTIMATE_ROUTE;
use super::plan_history::PLAN_LIMIT_HISTORY_ROUTE;
use super::profile::PROFILE_ROUTE;
use super::rate_limits::USAGE_ROUTE;
use super::task_usage::TASK_USAGE_ROUTE;
use super::task_usage::TaskUsageQuery;
use super::task_usage::TaskUsageThread;
use super::task_usage::decode_task_usage;
use super::thread_usage::THREAD_USAGE_ROUTE;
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

const DAILY_USAGE_ROUTE: &str = "usage/daily-token-usage-breakdown";
const CREDIT_EVENTS_ROUTE: &str = "usage/credit-usage-events";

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

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Transport {
    Get,
    Json,
    Stream,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum ObservationKind {
    TaskUsage,
    ThreadUsageControl,
    PlanLimitHistory,
    DailyTokenUsageBreakdown,
    CreditUsageEvents,
    Profile,
    ThreadEstimate,
    RateLimits,
}

impl ObservationKind {
    fn route(self) -> &'static str {
        match self {
            Self::TaskUsage => TASK_USAGE_ROUTE,
            Self::ThreadUsageControl => THREAD_USAGE_ROUTE,
            Self::PlanLimitHistory => PLAN_LIMIT_HISTORY_ROUTE,
            Self::DailyTokenUsageBreakdown => DAILY_USAGE_ROUTE,
            Self::CreditUsageEvents => CREDIT_EVENTS_ROUTE,
            Self::Profile => PROFILE_ROUTE,
            Self::ThreadEstimate => THREAD_ESTIMATE_ROUTE,
            Self::RateLimits => USAGE_ROUTE,
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailureStage {
    Send,
    HttpStatus,
    ResponseTooLarge,
    ResponseCollection,
    ResponseUtf8,
    ResponseValidation,
    ResponseProjection,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum ErrorBodyKind {
    TooLarge,
    Unavailable,
    NotUtf8,
    Empty,
    HtmlOrMarkup,
    Text,
    Json,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum MessageClass {
    MentionsMissingThread,
    MentionsMissingRoute,
    MentionsUnavailableCapability,
    GenericNotFound,
}

#[derive(Serialize)]
pub struct UsageCaptureDiagnostics {
    endpoint: String,
    request_id: Option<String>,
    transport: Transport,
    observation_kind: ObservationKind,
    failure_stage: Option<FailureStage>,
    error_body: Option<UsageErrorDetail>,
}

impl UsageCaptureDiagnostics {
    fn new(url: &url::Url, observation_kind: ObservationKind, transport: Transport) -> Self {
        Self {
            endpoint: capture_endpoint(url, &format!("/{}", observation_kind.route())),
            request_id: None,
            transport,
            observation_kind,
            failure_stage: None,
            error_body: None,
        }
    }
}

#[derive(Serialize)]
struct UsageErrorDetail {
    kind: ErrorBodyKind,
    bytes: Option<usize>,
    provider_code: Option<&'static str>,
    provider_type: Option<&'static str>,
    message_class: Option<MessageClass>,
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
        let control = mode == UsageCaptureMode::ThreadUsageControl;
        let url = self.task_usage_url(threads)?;
        let (url, observation_kind) = if control {
            if threads.len() != 1 || !threads[0].descendant_thread_ids.is_empty() {
                return Err(anyhow::anyhow!(
                    "The thread-usage control requires exactly one root without descendants."
                ).into());
            }
            (self.route_url(THREAD_USAGE_ROUTE)?, ObservationKind::ThreadUsageControl)
        } else {
            (url, ObservationKind::TaskUsage)
        };
        let body = serde_json::to_vec(&TaskUsageQuery { threads })
            .map_err(|_| anyhow::anyhow!("Could not encode the task usage request."))?;
        if body.len() > MAX_QUERY_BYTES {
            return Err(anyhow::anyhow!("Task usage request exceeds 1 MiB.").into());
        }
        let (request, transport) = match mode {
            UsageCaptureMode::TaskStream => {
                // One frame of exactly the same JSON, with a known length.
                let len = body.len();
                let body = futures::stream::once(std::future::ready(Ok::<_, std::convert::Infallible>(body)));
                let request = self.request(Method::POST, url.as_str())
                    .headers(self.headers()?)
                    .header(http::header::CONTENT_TYPE, "application/json")
                    .header(http::header::CONTENT_LENGTH, len.to_string())
                    .body_stream(body);
                (request, Transport::Stream)
            }
            UsageCaptureMode::TaskJson => (
                self.task_usage_json_request(url.as_str(), threads)?,
                Transport::Json,
            ),
            UsageCaptureMode::ThreadUsageControl => (
                self.request(Method::POST, url.as_str())
                    .headers(self.headers()?)
                    .json(&super::thread_usage::ThreadUsageQueryRequest {
                        thread_ids: &[threads[0].thread_id.as_str()],
                    }),
                Transport::Json,
            ),
        };
        let diagnostics = UsageCaptureDiagnostics::new(&url, observation_kind, transport);
        self.capture_usage_response(request, diagnostics, |body| {
            if control {
                let requested = HashSet::from([threads[0].thread_id.as_str()]);
                let rows = super::thread_usage::decode_thread_usage(body, &requested)
                    .map_err(|_| FailureStage::ResponseValidation)?;
                Ok(serde_json::json!({
                    "requested_thread_returned": !rows.is_empty(),
                    "weekly_allowance_measurement": false,
                }))
            } else {
                decode_task_usage(threads, body).map_err(|_| FailureStage::ResponseValidation)?;
                project_task_usage(body).ok_or(FailureStage::ResponseProjection)
            }
        }).await
    }

    /// Read the existing history route once, without assigning account totals to tasks.
    pub async fn capture_plan_limit_history(
        &self,
    ) -> Result<(Option<http::StatusCode>, Option<serde_json::Value>, UsageCaptureDiagnostics), RequestError> {
        let url = self.plan_limit_history_url()?;
        let request = self.request(Method::GET, url.as_str()).headers(self.headers()?);
        let diagnostics =
            UsageCaptureDiagnostics::new(&url, ObservationKind::PlanLimitHistory, Transport::Get);
        self.capture_usage_response(request, diagnostics, |body| {
            let history = super::plan_history::decode_plan_limit_history(body)
                .map_err(|_| FailureStage::ResponseValidation)?;
            Ok(project_history(history))
        }).await
    }

    /// Read one bounded account observation. Use `Client::new_for_usage_diagnostics`
    /// to disable protocol retries and transport logging as well as redirects.
    pub async fn capture_account_usage(
        &self,
        probe: AccountUsageCapture<'_>,
    ) -> Result<(Option<http::StatusCode>, Option<Value>, UsageCaptureDiagnostics), RequestError> {
        let (url, observation_kind) = match probe {
            AccountUsageCapture::Daily { start_date, end_date } => {
                if !valid_usage_date(start_date) || !valid_usage_date(end_date) || start_date > end_date {
                    return Err(anyhow::anyhow!("Expected ordered UTC dates (YYYY-MM-DD).").into());
                }
                let mut url = self.route_url(DAILY_USAGE_ROUTE)?;
                url.query_pairs_mut()
                    .append_pair("start_date", start_date)
                    .append_pair("end_date", end_date)
                    .append_pair("group_by", "day");
                (url, ObservationKind::DailyTokenUsageBreakdown)
            }
            AccountUsageCapture::CreditEvents => (
                self.route_url(CREDIT_EVENTS_ROUTE)?,
                ObservationKind::CreditUsageEvents,
            ),
            AccountUsageCapture::Profile => (self.route_url(PROFILE_ROUTE)?, ObservationKind::Profile),
            AccountUsageCapture::ThreadEstimate { thread_id, turn_id } => {
                if [thread_id, turn_id].iter().any(|id| id.trim().is_empty() || id.len() > 512) {
                    return Err(anyhow::anyhow!("Expected one thread ID and one turn ID.").into());
                }
                (self.route_url(THREAD_ESTIMATE_ROUTE)?, ObservationKind::ThreadEstimate)
            }
            AccountUsageCapture::RateLimits { .. } => {
                (self.route_url(USAGE_ROUTE)?, ObservationKind::RateLimits)
            }
        };
        let (request, transport) = match probe {
            AccountUsageCapture::ThreadEstimate { thread_id, turn_id } => (
                self.capture_thread_estimate_request(url.as_str(), thread_id, turn_id)?,
                Transport::Json,
            ),
            _ => {
                let mut request = self.request(Method::GET, url.as_str()).headers(self.headers()?);
                if matches!(probe, AccountUsageCapture::RateLimits { pricing_chooser: true }) {
                    request = request.header("x-openai-codex-pricing-chooser", "1");
                }
                (request, Transport::Get)
            }
        };
        let diagnostics = UsageCaptureDiagnostics::new(&url, observation_kind, transport);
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
        project: impl FnOnce(&str) -> Result<serde_json::Value, FailureStage>,
    ) -> Result<(Option<http::StatusCode>, Option<serde_json::Value>, UsageCaptureDiagnostics), RequestError> {
        const MAX_HTTP_TIME: std::time::Duration = std::time::Duration::from_secs(15);
        const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
        const MAX_ERROR_BYTES: usize = 16 * 1024;
        let request = request
            .redirect_filter(|_| false)
            .timeout(self.request_timeout.unwrap_or(MAX_HTTP_TIME).min(MAX_HTTP_TIME));
        let Ok(response) = codex_http_client::with_dispatch_guard(
            self.auth_provider.dispatch_guard(), request.send(),
        ).await else {
            diagnostics.failure_stage = Some(FailureStage::Send);
            return Ok((None, None, diagnostics));
        };
        let status = response.status();
        diagnostics.request_id = provider_request_id(response.headers());
        if !status.is_success() {
            diagnostics.failure_stage = Some(FailureStage::HttpStatus);
            diagnostics.error_body = Some(match codex_http_client::collect_response_body(
                response.bytes_stream(), MAX_ERROR_BYTES,
            ).await {
                Ok(bytes) => classify_usage_error(&bytes),
                Err(codex_http_client::TransportError::ResponseTooLarge { .. }) => error_detail(ErrorBodyKind::TooLarge, None),
                Err(_) => error_detail(ErrorBodyKind::Unavailable, None),
            });
            return Ok((Some(status), None, diagnostics));
        }
        let projection = async {
            let bytes = codex_http_client::collect_response_body(response.bytes_stream(), MAX_RESPONSE_BYTES)
                .await
                .map_err(|error| match error {
                    codex_http_client::TransportError::ResponseTooLarge { .. } => FailureStage::ResponseTooLarge,
                    _ => FailureStage::ResponseCollection,
                })?;
            let body = std::str::from_utf8(&bytes).map_err(|_| FailureStage::ResponseUtf8)?;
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
    codex_api::REQUEST_ID_HEADERS
        .into_iter()
        .chain(["openai-request-id", "x-openai-request-id"])
        .filter_map(|name| headers.get(name)?.to_str().ok())
        .find(|id| {
            let token = id.strip_prefix("req_").unwrap_or(id);
            (16..=64).contains(&token.len())
                && token.bytes().filter(u8::is_ascii_hexdigit).count() >= 16
                && token.bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        })
        .map(str::to_owned)
}

fn error_detail(kind: ErrorBodyKind, bytes: Option<usize>) -> UsageErrorDetail {
    UsageErrorDetail { kind, bytes, provider_code: None, provider_type: None, message_class: None }
}

// Never echo an arbitrary code, message, header, HTML, or body. Even provider
// diagnostics can contain credentials, identifiers, or reflected request data.
fn classify_usage_error(bytes: &[u8]) -> UsageErrorDetail {
    let length = Some(bytes.len());
    let Ok(text) = std::str::from_utf8(bytes) else { return error_detail(ErrorBodyKind::NotUtf8, length) };
    if text.trim().is_empty() { return error_detail(ErrorBodyKind::Empty, length); }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        let kind = if text.trim_start().starts_with('<') {
            ErrorBodyKind::HtmlOrMarkup
        } else {
            ErrorBodyKind::Text
        };
        return error_detail(kind, length);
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
            ("thread not found", MessageClass::MentionsMissingThread),
            ("no route", MessageClass::MentionsMissingRoute),
            ("route not found", MessageClass::MentionsMissingRoute),
            ("not available for", MessageClass::MentionsUnavailableCapability),
            ("not found", MessageClass::GenericNotFound),
        ].into_iter().find_map(|(snippet, class)| prefix.contains(snippet).then_some(class))
    });
    UsageErrorDetail {
        provider_code: known(code), provider_type: known(ty), message_class,
        ..error_detail(ErrorBodyKind::Json, length)
    }
}
