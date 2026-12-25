//! Reusable HTTP client and request-builder wrappers.

use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use opentelemetry::global;
use opentelemetry::propagation::Injector;
use reqwest::Method;
use tokio::time::Instant;
use tracing::Span;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::RouteAwareRequestError;
use crate::route_aware_client_pool::before_deadline;
use crate::route_aware_client_pool::check_deadline;

const REQUEST_FAILED: &str = "Request failed";

pub type HttpError = reqwest::Error;
pub type HttpResponse = reqwest::Response;

/// Concrete transport, only accessible inside the route-aware pool.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedHttpClient {
    inner: reqwest::Client,
    request_logging: RequestLogging,
}

impl ResolvedHttpClient {
    pub(crate) fn from_parts(inner: reqwest::Client, request_logging: RequestLogging) -> Self {
        Self { inner, request_logging }
    }

    pub(crate) async fn execute_without_request_logging(
        &self,
        mut request: reqwest::Request,
        deadline: Option<Instant>,
    ) -> Result<HttpResponse, RouteAwareRequestError> {
        request.headers_mut().extend(trace_headers());
        before_deadline(deadline, crate::admit_dispatch(async {
            check_deadline(deadline)?;
            if let Some(deadline) = deadline {
                request.set_deadline(deadline);
            }
            crate::transport::record_send_started();
            crate::dispatch::observe_network_poll(self.inner.execute(request))
                .await
                .map_err(RouteAwareRequestError::Request)
        }))
        .await?
        .map_err(RouteAwareRequestError::Build)?
    }

    pub(crate) fn log_response(&self, method: &Method, url: &str, response: &reqwest::Response) {
        if self.request_logging == RequestLogging::Enabled {
            let url = diagnostic_url(url);
            tracing::debug!(
                method = %method,
                url = %url,
                status = %response.status(),
                headers = ?diagnostic_response_headers(response.headers()),
                version = ?response.version(),
                "Request completed"
            );
        }
    }

    pub(crate) fn log_error(&self, method: &Method, url: &str, error: &reqwest::Error) {
        if self.request_logging == RequestLogging::Enabled {
            let url = diagnostic_url(url);
            tracing::debug!(
                method = %method,
                url = %url,
                status = error.status().map(|status| status.as_u16()),
                error = %diagnostic_error(error),
                "{REQUEST_FAILED}"
            );
        }
    }
    pub(crate) fn log_error_summary(&self, method: &Method, url: &str, error: &reqwest::Error) {
        if self.request_logging == RequestLogging::Enabled {
            let url = diagnostic_url(url);
            tracing::debug!(
                method = %method,
                url = %url,
                status = error.status().map(|status| status.as_u16()),
                is_timeout = error.is_timeout(),
                is_connect = error.is_connect(),
                "{REQUEST_FAILED}"
            );
        }
    }

}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RequestLogging {
    #[default]
    Enabled,
    Disabled,
}

/// Strip userinfo, query parameters and fragments for diagnostics only.
/// The transport must retain the original URL.
pub fn diagnostic_url(raw: &str) -> String {
    let Ok(mut url) = reqwest::Url::parse(raw) else {
        return "<invalid URL>".to_string();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn diagnostic_error(error: &reqwest::Error) -> String {
    let message = error.to_string();
    match error.url() {
        Some(url) => message.replace(url.as_str(), &diagnostic_url(url.as_str())),
        None => message,
    }
}

fn diagnostic_response_headers(headers: &HeaderMap) -> HeaderMap {
    let mut redacted = HeaderMap::new();
    for (name, value) in headers {
        if matches!(
            name.as_str(),
            "content-type" | "content-length" | "x-request-id" | "request-id"
        ) && value.as_bytes().len() <= 256
        {
            redacted.append(name, value.clone());
        }
    }
    redacted
}

/// Add every value of each default header absent from the request.
pub fn apply_default_headers(headers: &mut HeaderMap, defaults: &HeaderMap) {
    for name in defaults.keys() {
        if !headers.contains_key(name) {
            for value in defaults.get_all(name) {
                headers.append(name, value.clone());
            }
        }
    }
}

struct HeaderMapInjector<'a>(&'a mut HeaderMap);

impl<'a> Injector for HeaderMapInjector<'a> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, val);
        }
    }
}

pub(crate) fn trace_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    global::get_text_map_propagator(|prop| {
        prop.inject_context(
            &Span::current().context(),
            &mut HeaderMapInjector(&mut headers),
        );
    });
    headers
}

