use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use codex_exec_server::ExecServerError;
use codex_exec_server::HttpClient;
use codex_exec_server::HttpHeader;
use codex_exec_server::HttpRedirectPolicy;
use codex_exec_server::HttpRequestParams;
use codex_exec_server::HttpResponseBodyStream;
use http::HeaderMap;
use http::HeaderValue;
use oauth2::HttpRequest;
use oauth2::HttpResponse;
use rmcp::transport::auth::OAuthHttpClient;
use rmcp::transport::auth::OAuthHttpClientError;
use rmcp::transport::auth::OAuthHttpClientFuture;
use rmcp::transport::auth::OAuthHttpRedirectPolicy;
use rmcp::transport::auth::OAuthHttpRequest;

use crate::oauth::OAuthRequestAuthority;

const MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES: usize = 1024 * 1024;
static NEXT_OAUTH_REQUEST_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct OAuthHttpClientAdapter {
    http_client: Arc<dyn HttpClient>,
    default_headers: HeaderMap,
    resource_origin: url::Origin,
    timeout_cap: Option<Duration>,
    authority: Option<OAuthRequestAuthority>,
    resource_override: Option<String>,
}

enum OAuthHttpResponse {
    Complete(HttpResponse),
    Redirect { status: u16, location: HeaderValue },
}

impl OAuthHttpClientAdapter {
    pub(crate) fn new(
        http_client: Arc<dyn HttpClient>,
        resource_url: &str,
        default_headers: HeaderMap,
    ) -> Result<Self, OAuthHttpClientError> {
        let resource = url::Url::parse(resource_url)
            .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
        if !matches!(resource.scheme(), "http" | "https") || resource.host_str().is_none() {
            return Err(OAuthHttpClientError::from(
                "MCP resource URL must be HTTP(S) with a host",
            ));
        }
        Ok(Self {
            http_client,
            default_headers,
            resource_origin: resource.origin(),
            timeout_cap: None,
            authority: None,
            resource_override: None,
        })
    }

    pub(crate) fn with_authority(mut self, authority: OAuthRequestAuthority) -> Self {
        self.authority = Some(authority);
        self
    }

    pub(crate) fn with_resource_override(mut self, resource: Option<&str>) -> Self {
        self.resource_override = resource.map(str::to_owned);
        self
    }

    /// Bounds every request, including one for which rmcp suggests no timeout.
    pub(crate) fn with_timeout_cap(mut self, cap: Duration) -> Self {
        self.timeout_cap = Some(cap);
        self
    }

    pub(crate) async fn execute_request(
        &self,
        request: HttpRequest,
        redirect_policy: OAuthHttpRedirectPolicy,
        timeout: Option<Duration>,
        read_response_body: bool,
    ) -> Result<HttpResponse, OAuthHttpClientError> {
        let follow = match redirect_policy {
            OAuthHttpRedirectPolicy::Follow => true,
            OAuthHttpRedirectPolicy::Stop => false,
            _ => {
                return Err(OAuthHttpClientError::from(
                    "unsupported OAuth HTTP redirect policy",
                ));
            }
        };
        let timeout = match self.timeout_cap {
            Some(cap) => Some(timeout.map_or(cap, |value| value.min(cap))),
            None => timeout,
        };
        let deadline = timeout
            .map(|value| {
                tokio::time::Instant::now()
                    .checked_add(value)
                    .ok_or_else(|| OAuthHttpClientError::from("OAuth HTTP timeout is too large"))
            })
            .transpose()?;
        let (mut parts, mut body) = request.into_parts();
        let mut refresh = false;
        if parts.method == http::Method::POST
            && parts.headers.get(http::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.split(';').next() == Some("application/x-www-form-urlencoded"))
        {
            let fields = url::form_urlencoded::parse(&body).into_owned().collect::<Vec<_>>();
            let grant = fields.iter().find_map(|(key, value)| {
                (key == "grant_type").then_some(value.as_str())
            });
            refresh = grant == Some("refresh_token");
            if let Some(resource) = &self.resource_override
                && matches!(grant, Some("authorization_code" | "refresh_token"))
            {
                // rmcp has no public resource setter. Replace its indicator
                // without changing the MCP discovery URL/origin.
                body = url::form_urlencoded::Serializer::new(String::new())
                    .extend_pairs(fields.into_iter().filter(|(name, _)| name != "resource"))
                    .append_pair("resource", resource)
                    .finish().into_bytes();
                parts.headers.remove(http::header::CONTENT_LENGTH);
            }
        }
        let mut url = url::Url::parse(&parts.uri.to_string())
            .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
        for hop in 0..=10 {
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(OAuthHttpClientError::from(
                    "OAuth HTTP requires an HTTP(S) URL without userinfo",
                ));
            }
            let remaining = deadline
                .map(|deadline| {
                    deadline
                        .checked_duration_since(tokio::time::Instant::now())
                        .filter(|value| !value.is_zero())
                        .ok_or_else(|| OAuthHttpClientError::from("OAuth HTTP request timed out"))
                })
                .transpose()?;
            let mut request = oauth2::http::Request::builder()
                .method(parts.method.clone())
                .uri(url.as_str())
                .body(body.clone())
                .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
            *request.headers_mut() = parts.headers.clone();
            let execute = self.execute_once(request, remaining, follow, refresh && hop == 0, read_response_body);
            let response = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, execute)
                    .await
                    .map_err(|_| OAuthHttpClientError::from("OAuth HTTP request timed out"))??,
                None => execute.await?,
            };
            let (status, location) = match response {
                OAuthHttpResponse::Complete(response) => {
                    // A definitive OAuth refusal (except invalid_grant) did
                    // not redeem the token. Leave the reservation in place
                    // for an interrupted, ambiguous or successful exchange.
                    if refresh
                        && let Some(authority) = &self.authority
                        && definite_refresh_refusal(&response)
                        && let Err(error) = authority.release_refresh().await
                    {
                        tracing::warn!(%error, "MCP OAuth refresh refusal could not be recorded");
                    }
                    return Ok(response);
                }
                OAuthHttpResponse::Redirect { status, location } => (status, location),
            };
            if hop == 10 {
                return Err(OAuthHttpClientError::from("too many OAuth HTTP redirects"));
            }
            let location = location
                .to_str()
                .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
            let next = url
                .join(location)
                .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
            if next.origin() != url.origin() {
                for name in [
                    "authorization",
                    "cookie",
                    "cookie2",
                    "proxy-authorization",
                    "www-authenticate",
                    "host",
                    "referer",
                ] {
                    parts.headers.remove(name);
                }
                let sensitive = parts
                    .headers
                    .iter()
                    .filter(|(_, value)| value.is_sensitive())
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                for name in sensitive {
                    parts.headers.remove(name);
                }
            }
            if ((status == 301 || status == 302) && parts.method == http::Method::POST)
                || (status == 303 && parts.method != http::Method::HEAD)
            {
                parts.method = http::Method::GET;
                body.clear();
                for name in [
                    "content-type",
                    "content-length",
                    "content-encoding",
                    "transfer-encoding",
                ] {
                    parts.headers.remove(name);
                }
            }
            url = next;
        }
        unreachable!("redirect loop returns at its bound")
    }

    async fn execute_once(
        &self,
        request: HttpRequest,
        timeout: Option<Duration>,
        follow: bool,
        reserve_refresh: bool,
        read_response_body: bool,
    ) -> Result<OAuthHttpResponse, OAuthHttpClientError> {
        let (parts, body) = request.into_parts();
        let target = url::Url::parse(&parts.uri.to_string())
            .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
        let mut headers = if target.origin() == self.resource_origin {
            self.default_headers.clone()
        } else {
            HeaderMap::new()
        };
        for name in parts.headers.keys() {
            headers.remove(name);
        }
        headers.extend(parts.headers);
        let headers = headers
            .iter()
            .map(|(name, value)| HttpHeader::from_bytes(name.as_str(), value.as_bytes()))
            .collect();
        let timeout = match self.timeout_cap {
            Some(cap) => Some(timeout.map_or(cap, |timeout| timeout.min(cap))),
            None => timeout,
        };
        let timeout_ms = timeout.map(|timeout| {
            u64::try_from(timeout.as_millis())
                .unwrap_or(u64::MAX)
                .max(1)
        });
        let request_id = NEXT_OAUTH_REQUEST_ID.fetch_add(1, Ordering::Relaxed);
        let params = HttpRequestParams {
            method: parts.method.to_string(),
            url: parts.uri.to_string(),
            headers,
            body: (!body.is_empty()).then_some(body.into()),
            timeout_ms,
            redirect_policy: HttpRedirectPolicy::Stop,
            request_id: format!("oauth-request-{request_id}"),
            stream_response: true,
        };
        if let Some(authority) = &self.authority {
            let admission = if reserve_refresh {
                authority.reserve_refresh().await
            } else {
                authority.check().await
            };
            admission.map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
        }
        let (response, body_stream) = self
            .http_client
            .http_request_stream(params)
            .await
            .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
        let mut builder = oauth2::http::Response::builder().status(response.status);
        for header in response.headers {
            let value = HeaderValue::from_bytes(header.value.as_bytes())
                .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
            builder = builder.header(header.name, value);
        }
        let response = builder
            .body(())
            .map_err(|error| OAuthHttpClientError::from(error.to_string()))?;
        let status = response.status().as_u16();
        if follow
            && matches!(status, 301 | 302 | 303 | 307 | 308)
            && let Some(location) = response.headers().get(http::header::LOCATION)
        {
            // Dropping the stream cancels a remote body or discards a local one.
            return Ok(OAuthHttpResponse::Redirect {
                status,
                location: location.clone(),
            });
        }
        let body = if read_response_body {
            read_oauth_response_body(body_stream)
                .await
                .map_err(|error| OAuthHttpClientError::from(error.to_string()))?
        } else {
            drop(body_stream);
            Vec::new()
        };
        Ok(OAuthHttpResponse::Complete(response.map(|()| body)))
    }
}

fn definite_refresh_refusal(response: &HttpResponse) -> bool {
    if !matches!(response.status().as_u16(), 400 | 401 | 429 | 503) {
        return false;
    }
    let Ok(body) = serde_json::from_slice::<serde_json::Value>(response.body()) else {
        return false;
    };
    matches!(
        body.get("error").and_then(serde_json::Value::as_str),
        Some("invalid_request" | "invalid_client" | "unauthorized_client"
            | "unsupported_grant_type" | "invalid_scope" | "temporarily_unavailable")
    )
}

pub(crate) async fn read_oauth_response_body(
    mut body_stream: HttpResponseBodyStream,
) -> Result<Vec<u8>, ExecServerError> {
    let mut body = Vec::new();
    while let Some(chunk) = body_stream.recv_bytes().await? {
        if chunk.len() > MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES - body.len() {
            return Err(ExecServerError::HttpRequest(format!(
                "OAuth HTTP response body exceeds {MAX_OAUTH_HTTP_RESPONSE_BODY_BYTES} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

impl OAuthHttpClient for OAuthHttpClientAdapter {
    fn execute(&self, request: OAuthHttpRequest) -> OAuthHttpClientFuture<'_> {
        Box::pin(self.execute_request(
            request.request,
            request.redirect_policy,
            request.timeout,
            request.read_response_body,
        ))
    }
}

