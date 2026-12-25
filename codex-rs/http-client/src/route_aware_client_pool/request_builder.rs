//! Owns assembly of one route-aware request.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::TryStream;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::header::CONTENT_TYPE;
use reqwest::IntoUrl;
use serde::Serialize;
use tokio::time::Instant;

use super::RouteAwareClientPool;
use super::request_error::RouteAwareRequestError;
use super::validate_request_url;

#[must_use = "requests are not sent unless `send` is awaited"]
pub struct RouteAwareRequestBuilder {
    pool: RouteAwareClientPool,
    request: Result<reqwest::Request, RouteAwareRequestError>,
    redirect_filter: Option<RedirectFilter>,
    deadline: Option<Instant>,
}

pub(super) type RedirectFilter = Arc<dyn Fn(&reqwest::Url) -> bool + Send + Sync>;

impl fmt::Debug for RouteAwareRequestBuilder {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let request = self.request.as_ref().ok();
        formatter
            .debug_struct("RouteAwareRequestBuilder")
            .field("pool", &self.pool)
            .field("method", &request.map(reqwest::Request::method))
            .field("url", &request.map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

impl RouteAwareRequestBuilder {
    pub(super) fn new<U>(pool: RouteAwareClientPool, method: Method, url: U) -> Self
    where
        U: IntoUrl,
    {
        let request = url
            .into_url()
            .map_err(RouteAwareRequestError::Request)
            .and_then(|url| {
                validate_request_url(&url)?;
                Ok(reqwest::Request::new(method, url))
            });
        Self {
            pool,
            request,
            redirect_filter: None,
            deadline: None,
        }
    }

    /// Restricts the redirect targets this request may follow.
    ///
    /// The filter runs for every redirect hop the pool would follow, after the pool's own
    /// `http`/`https` check and before that hop is routed or sent. A refused target fails the
    /// request with [`RouteAwareRequestError::RedirectRefused`], so nothing (including a signed
    /// path or query) is sent to it. Requests without a filter, and pools that do not follow
    /// redirects, are unaffected.
    pub fn redirect_filter<F>(mut self, allow: F) -> Self
    where
        F: Fn(&reqwest::Url) -> bool + Send + Sync + 'static,
    {
        self.redirect_filter = Some(Arc::new(allow));
        self
    }

    pub fn headers(mut self, headers: HeaderMap) -> Self {
        if let Ok(request) = &mut self.request {
            request.headers_mut().extend(headers);
        }
        self
    }

    pub fn header<K, V>(mut self, key: K, value: V) -> Self
    where
        HeaderName: TryFrom<K>,
        <HeaderName as TryFrom<K>>::Error: Into<http::Error>,
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<http::Error>,
    {
        if let Ok(request) = &mut self.request {
            let header = HeaderName::try_from(key)
                .map_err(Into::into)
                .and_then(|key| {
                    HeaderValue::try_from(value)
                        .map(|value| (key, value))
                        .map_err(Into::into)
                });
            match header {
                Ok((key, value)) => {
                    request.headers_mut().append(key, value);
                }
                Err(error) => {
                    self.request = Err(RouteAwareRequestError::Build(error.to_string()));
                }
            }
        }
        self
    }

    pub fn bearer_auth(mut self, token: impl std::fmt::Display) -> Self {
        if let Ok(request) = &mut self.request {
            match HeaderValue::from_str(&format!("Bearer {token}")) {
                Ok(mut value) => {
                    value.set_sensitive(true);
                    request.headers_mut().append(http::header::AUTHORIZATION, value);
                }
                Err(error) => self.request = Err(RouteAwareRequestError::Build(error.to_string())),
            }
        }
        self
    }

    /// Sets a timeout for the request as a whole.
    ///
    /// The budget starts before outbound-route resolution and covers selecting or constructing a
    /// pooled client, establishing a connection, sending the request, and awaiting the response.
    /// Use [`HttpClientBuilder::connect_timeout`] when only connection establishment should be
    /// bounded.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        if let Ok(request) = &mut self.request {
            *request.timeout_mut() = Some(timeout);
        }
        self
    }

    /// Caps this send at a caller-owned absolute cutoff, including route lookup,
    /// redirects, and transport polling. A shorter relative timeout still applies.
    pub fn deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn json<T>(mut self, value: &T) -> Self
    where
        T: ?Sized + Serialize,
    {
        if let Ok(request) = &mut self.request {
            match serde_json::to_vec(value) {
                Ok(body) => {
                    if !request.headers().contains_key(CONTENT_TYPE) {
                        request
                            .headers_mut()
                            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                    }
                    *request.body_mut() = Some(body.into());
                }
                Err(error) => {
                    self.request = Err(RouteAwareRequestError::Build(error.to_string()));
                }
            }
        }
        self
    }

    /// Appends URL query pairs to the request.
    pub fn query<K, V>(mut self, query: &[(K, V)]) -> Self
    where
        K: AsRef<str>,
        V: ToString,
    {
        if let Ok(request) = &mut self.request {
            let mut pairs = request.url_mut().query_pairs_mut();
            for (key, value) in query {
                pairs.append_pair(key.as_ref(), &value.to_string());
            }
        }
        self
    }

    pub fn body<B>(mut self, body: B) -> Self
    where
        B: Into<reqwest::Body>,
    {
        if let Ok(request) = &mut self.request {
            *request.body_mut() = Some(body.into());
        }
        self
    }

    /// Sets a streaming request body without exposing the underlying HTTP implementation.
    pub fn body_stream<S>(mut self, stream: S) -> Self
    where
        S: TryStream + Send + 'static,
        S::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
        Bytes: From<S::Ok>,
    {
        if let Ok(request) = &mut self.request {
            *request.body_mut() = Some(reqwest::Body::wrap_stream(stream));
        }
        self
    }

    pub async fn send(self) -> Result<reqwest::Response, RouteAwareRequestError> {
        let result = self.send_tracking_initial_connect(None, &mut false).await;
        if result.is_ok() {
            crate::transport::record_headers_received();
        }
        result
    }

    pub(crate) async fn send_tracking_initial_connect(
        self,
        header_deadline: Option<Instant>,
        initial_request_not_sent: &mut bool,
    ) -> Result<reqwest::Response, RouteAwareRequestError> {
        self.pool
            .send(
                self.request?,
                self.redirect_filter,
                self.deadline,
                header_deadline,
                initial_request_not_sent,
            )
            .await
    }
}
