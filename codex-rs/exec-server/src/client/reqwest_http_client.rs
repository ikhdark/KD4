//! Shared-transport-backed `HttpClient` implementation.
//!
//! This code runs wherever the real network request should originate:
//! - in a local environment, that means the orchestrator process
//! - in a remote environment, that means the remote runtime after the
//!   orchestrator has forwarded `http/request` over JSON-RPC

use std::error::Error as StdError;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;

use codex_exec_server_protocol::JSONRPCErrorError;
use codex_http_client::ClientRouteClass;
use codex_http_client::HttpClient as SharedHttpClient;
use codex_http_client::HttpClientBuilder;
use codex_http_client::HttpClientFactory;
use codex_http_client::HttpError;
use codex_http_client::HttpResponse;
use codex_http_client::OutboundProxyPolicy;
use codex_http_client::RouteAwareClientPool;
use futures::FutureExt;
use futures::StreamExt;
use futures::future::BoxFuture;
use http::HeaderMap;
use http::HeaderName;
use http::HeaderValue;
use http::Method;
use http::Uri;
use tokio::sync::watch;
use tracing::Instrument;

use super::HttpResponseBodyStream;
use super::response_body_stream::HTTP_BODY_FRAGMENT_BYTES;
use super::response_body_stream::send_body_delta;
use crate::HttpClient;
use crate::client::ExecServerError;
use crate::protocol::HttpHeader;
use crate::protocol::HttpRedirectPolicy;
use crate::protocol::HttpRequestBodyDeltaNotification;
use crate::protocol::HttpRequestParams;
use crate::protocol::HttpRequestResponse;
use crate::rpc::RpcNotificationSender;
use crate::rpc::internal_error;
use crate::rpc::invalid_params;

/// `HttpClient` implementation that performs the actual HTTP request with
/// the repository-owned HTTP transport.
#[derive(Clone, Default)]
pub struct ReqwestHttpClient;

/// The orchestrator's local HTTP capability. Unconfigured callers and remote
/// executors still use the transport-default runner under their own authority.
#[derive(Debug)]
pub(crate) struct ConfiguredReqwestHttpClient {
    routed: Option<RoutedHttpClients>,
}

#[derive(Debug)]
struct RoutedHttpClients {
    follow: RouteAwareClientPool,
    stop: RouteAwareClientPool,
}

impl ConfiguredReqwestHttpClient {
    pub(crate) fn new(factory: HttpClientFactory) -> Self {
        let routed = (factory.outbound_proxy_policy() == OutboundProxyPolicy::RespectSystemProxy)
            .then(|| RoutedHttpClients {
                follow: RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_request_logging(
                    factory.clone(),
                    ClientRouteClass::Other,
                ),
                stop: RouteAwareClientPool::with_chatgpt_cloudflare_cookies_without_redirects_or_request_logging(
                    factory,
                    ClientRouteClass::Other,
                ),
            });
        Self { routed }
    }

    fn pool(&self, policy: HttpRedirectPolicy) -> Option<&RouteAwareClientPool> {
        self.routed.as_ref().map(|clients| match policy {
            HttpRedirectPolicy::Follow => &clients.follow,
            HttpRedirectPolicy::Stop => &clients.stop,
        })
    }
}

/// Streaming response state held between the initial HTTP response and
/// downstream body-delta forwarding.
pub(crate) struct PendingReqwestHttpBodyStream {
    pub(crate) request_id: String,
    pub(crate) response: HttpResponse,
}

/// Validates `http/request` parameters and runs the actual HTTP call used
/// by the exec-server route and the local [`HttpClient`] backend.
pub(crate) struct ReqwestHttpRequestRunner {
    redirect_policy: HttpRedirectPolicy,
    timeout: Option<Duration>,
}

type ClientPreparation = Result<Arc<SharedHttpClient>, String>;

struct ReqwestHttpClientSlot {
    ready: OnceLock<Arc<SharedHttpClient>>,
    // Protect only publication of one blocking job, not certificate or client construction.
    preparing: Mutex<Option<watch::Receiver<Option<ClientPreparation>>>>,
}

impl ReqwestHttpClientSlot {
    const fn new() -> Self {
        Self {
            ready: OnceLock::new(),
            preparing: Mutex::new(None),
        }
    }

    fn for_policy(redirect_policy: HttpRedirectPolicy) -> &'static Self {
        match redirect_policy {
            HttpRedirectPolicy::Follow => &FOLLOW_REDIRECTS_CLIENT,
            HttpRedirectPolicy::Stop => &STOP_REDIRECTS_CLIENT,
        }
    }

    async fn get_or_prepare(
        &'static self,
        redirect_policy: HttpRedirectPolicy,
    ) -> ClientPreparation {
        if let Some(client) = self.ready.get() {
            return Ok(Arc::clone(client));
        }
        let mut attempt = {
            let mut preparing = self
                .preparing
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(receive) = preparing.as_ref().filter(|rx| rx.has_changed().is_ok()) {
                receive.clone()
            } else {
                // A finished attempt publishes success before dropping its sender.
                if let Some(client) = self.ready.get() {
                    return Ok(Arc::clone(client));
                }
                let (publish, receive) = watch::channel(None);
                *preparing = Some(receive.clone());
                // The worker, not a request, owns publication. A caller's cancellation or
                // deadline drops only its wait; a failed/aborted worker does not cache failure.
                tokio::task::spawn_blocking(move || {
                    let result = ReqwestHttpClient::build_client(redirect_policy)
                        .map(Arc::new)
                        .map_err(|error| error.to_string());
                    if let Ok(client) = &result {
                        let _ = self.ready.set(Arc::clone(client));
                    }
                    publish.send_replace(Some(result));
                });
                receive
            }
        };
        let result = attempt
            .wait_for(Option::is_some)
            .await
            .map_err(|_| "http client preparation failed: worker stopped without a result".to_string())?
            .clone();
        result.unwrap_or_else(|| Err("http client preparation result is missing".into()))
    }
}

static FOLLOW_REDIRECTS_CLIENT: ReqwestHttpClientSlot = ReqwestHttpClientSlot::new();
static STOP_REDIRECTS_CLIENT: ReqwestHttpClientSlot = ReqwestHttpClientSlot::new();

impl ReqwestHttpClient {
    fn build_client(
        redirect_policy: HttpRedirectPolicy,
    ) -> Result<SharedHttpClient, ExecServerError> {
        let builder = HttpClientBuilder::new().with_chatgpt_cloudflare_cookie_store();
        let builder = match redirect_policy {
            HttpRedirectPolicy::Follow => builder,
            HttpRedirectPolicy::Stop => builder.without_redirects(),
        };
        builder
            .build_with_transport_default_proxy()
            .map_err(|error| ExecServerError::HttpRequest(error.to_string()))
    }
}

impl HttpClient for ReqwestHttpClient {
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        local_request(params, None).boxed()
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        local_request_stream(params, None).boxed()
    }
}

impl HttpClient for ConfiguredReqwestHttpClient {
    fn http_request(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<HttpRequestResponse, ExecServerError>> {
        let pool = self.pool(params.redirect_policy);
        local_request(params, pool).boxed()
    }

    fn http_request_stream(
        &self,
        params: HttpRequestParams,
    ) -> BoxFuture<'_, Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError>> {
        let pool = self.pool(params.redirect_policy);
        local_request_stream(params, pool).boxed()
    }
}

async fn local_request(
    params: HttpRequestParams,
    pool: Option<&RouteAwareClientPool>,
) -> Result<HttpRequestResponse, ExecServerError> {
    let runner = ReqwestHttpRequestRunner::new(params.timeout_ms, params.redirect_policy);
    let (response, _) = runner
        .run_with_pool(
            HttpRequestParams { stream_response: false, ..params },
            pool,
        )
        .await
        .map_err(local_request_error)?;
    Ok(response)
}

async fn local_request_stream(
    params: HttpRequestParams,
    pool: Option<&RouteAwareClientPool>,
) -> Result<(HttpRequestResponse, HttpResponseBodyStream), ExecServerError> {
    let runner = ReqwestHttpRequestRunner::new(params.timeout_ms, params.redirect_policy);
    let (response, pending_stream) = runner
        .run_with_pool(
            HttpRequestParams { stream_response: true, ..params },
            pool,
        )
        .await
        .map_err(local_request_error)?;
    let pending_stream = pending_stream.ok_or_else(|| {
        ExecServerError::Protocol(
            "http request stream did not return a response body stream".to_string(),
        )
    })?;
    Ok((
        response,
        HttpResponseBodyStream::local(pending_stream.response),
    ))
}

fn local_request_error(error: JSONRPCErrorError) -> ExecServerError {
    ExecServerError::Server {
        code: error.code,
        message: error.message,
        data: error.data,
    }
}

impl ReqwestHttpRequestRunner {
    pub(crate) fn new(timeout_ms: Option<u64>, redirect_policy: HttpRedirectPolicy) -> Self {
        Self {
            redirect_policy,
            timeout: timeout_ms.map(Duration::from_millis),
        }
    }

    pub(crate) async fn run(
        &self,
        params: HttpRequestParams,
    ) -> Result<(HttpRequestResponse, Option<PendingReqwestHttpBodyStream>), JSONRPCErrorError> {
        self.run_with_pool(params, None).await
    }

    async fn run_with_pool(
        &self,
        params: HttpRequestParams,
        pool: Option<&RouteAwareClientPool>,
    ) -> Result<(HttpRequestResponse, Option<PendingReqwestHttpBodyStream>), JSONRPCErrorError> {
        let deadline = self
            .timeout
            .map(|timeout| {
                tokio::time::Instant::now()
                    .checked_add(timeout)
                    .ok_or_else(|| invalid_params("http/request timeout is too large".into()))
            })
            .transpose()?;
        let method = Method::from_bytes(params.method.as_bytes())
            .map_err(|error| invalid_params(format!("http/request method is invalid: {error}")))?;
        let url = params
            .url
            .parse::<Uri>()
            .map_err(|error| invalid_params(format!("http/request url is invalid: {error}")))?;
        match url.scheme_str() {
            Some("http") | Some("https") => {}
            scheme => {
                return Err(invalid_params(format!(
                    "http/request only supports http and https URLs, got {}",
                    scheme.unwrap_or("<missing>")
                )));
            }
        }

        let request_span = tracing::info_span!(
            "codex.exec_server.http_request",
            otel.kind = "client",
            http.request.method = method.as_str(),
            server.address = url.host().unwrap_or_default(),
            server.port = u64::from(url.port_u16().unwrap_or_else(|| if url.scheme_str() == Some("https") { 443 } else { 80 })),
            http.response.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
        );
        let mut headers = Self::build_headers(params.headers)?;
        codex_otel::inject_span_w3c_trace_headers(&request_span, &mut headers);
        let response = if let Some(pool) = pool {
            let mut request = pool
                .request(method.clone(), params.url.clone())
                .headers(headers);
            if let Some(deadline) = deadline {
                request = request.deadline(deadline);
            }
            if let Some(body) = params.body {
                request = request.body(body.into_inner());
            }
            request
                .send()
                .instrument(request_span.clone())
                .await
                .map_err(|error| {
                    let category = error.safe_category();
                    request_span.record("error.type", category);
                    if error.is_timeout() {
                        internal_error("http/request timed out".into())
                    } else {
                        internal_error(format!("http/request failed ({category})"))
                    }
                })?
        } else {
            // Client construction can read custom certificates and platform roots. Keep it off the
            // async worker and inside the same deadline as the request; this worker never sends HTTP.
            let prepare = ReqwestHttpClientSlot::for_policy(self.redirect_policy)
                .get_or_prepare(self.redirect_policy);
            let client = match deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, prepare)
                    .await
                    .map_err(|_| {
                        internal_error("http/request timed out preparing HTTP client".into())
                    })?,
                None => prepare.await,
            }
            .map_err(internal_error)?;
            let mut request = client
                .request(method.clone(), params.url.clone())
                .headers(headers);
            if let Some(deadline) = deadline {
                let timeout = deadline
                    .checked_duration_since(tokio::time::Instant::now())
                    .filter(|timeout| !timeout.is_zero())
                    .ok_or_else(|| {
                        internal_error("http/request timed out preparing HTTP client".into())
                    })?;
                request = request.timeout(timeout);
            }
            if let Some(body) = params.body {
                request = request.body(body.into_inner());
            }

            match request.send().instrument(request_span.clone()).await {
                Ok(response) => response,
                Err(error) => {
                    request_span.record("error.type", "request");
                    let error_message = error.to_string();
                    log_send_error(&method, error);
                    return Err(internal_error(format!(
                        "http/request failed: {error_message}"
                    )));
                }
            }
        };
        let status = response.status().as_u16();
        request_span.record("http.response.status_code", u64::from(status));
        let headers = Self::response_headers(response.headers())?;

        if params.stream_response {
            return Ok((
                HttpRequestResponse {
                    status,
                    headers,
                    body: Vec::new().into(),
                },
                Some(PendingReqwestHttpBodyStream {
                    request_id: params.request_id,
                    response,
                }),
            ));
        }

        let limit = crate::connection::MAX_FILE_PAYLOAD_BYTES;
        let unavailable = || {
            internal_error(format!(
                "http/request was sent and returned status {status}, but its body exceeds the {limit}-byte buffered response limit; use streaming (do not blindly retry the request)"
            ))
        };
        if response
            .content_length()
            .is_some_and(|length| length > limit as u64)
        {
            return Err(unavailable());
        }
        let body = codex_http_client::collect_response_body(response.bytes_stream(), limit).await.map_err(|error| {
            if matches!(error, codex_http_client::TransportError::ResponseTooLarge { .. }) {
                return unavailable();
            }
            internal_error(format!(
                "http/request was sent and returned status {status}, but its response body is unavailable: {error}"
            ))
        })?;

        Ok((
            HttpRequestResponse {
                status,
                headers,
                body: body.into(),
            },
            None,
        ))
    }

    pub(crate) async fn stream_body(
        pending_stream: PendingReqwestHttpBodyStream,
        notifications: RpcNotificationSender,
    ) {
        let PendingReqwestHttpBodyStream {
            request_id,
            response,
        } = pending_stream;
        Self::forward_body(request_id, response.bytes_stream(), notifications).await;
    }

    async fn forward_body(
        request_id: String,
        body: impl futures::Stream<Item = Result<bytes::Bytes, impl std::fmt::Display>>,
        notifications: RpcNotificationSender,
    ) {
        let mut seq = 1;
        futures::pin_mut!(body);
        while let Some(chunk) = body.next().await {
            match chunk {
                // No bytes means no wire delta. Still cooperate with cancellation
                // if the peer keeps supplying ready empty frames.
                Ok(bytes) if bytes.is_empty() => tokio::task::consume_budget().await,
                Ok(mut bytes) => loop {
                    // HTTP body frames are not a JSON-RPC size contract. Bound the base64
                    // expansion of each fragment well below the transport message limit.
                    let fragment = if bytes.len() > HTTP_BODY_FRAGMENT_BYTES {
                        bytes.split_to(HTTP_BODY_FRAGMENT_BYTES)
                    } else {
                        std::mem::take(&mut bytes)
                    };
                    if !send_body_delta(
                        &notifications,
                        HttpRequestBodyDeltaNotification {
                            request_id: request_id.clone(),
                            seq,
                            delta: Vec::from(fragment).into(),
                            done: false,
                            error: None,
                        },
                    )
                    .await
                    {
                        return;
                    }
                    seq += 1;
                    if bytes.is_empty() {
                        break;
                    }
                },
                Err(error) => {
                    let _ = send_body_delta(
                        &notifications,
                        HttpRequestBodyDeltaNotification {
                            request_id,
                            seq,
                            delta: Vec::new().into(),
                            done: true,
                            error: Some(error.to_string()),
                        },
                    )
                    .await;
                    return;
                }
            }
        }

        let _ = send_body_delta(
            &notifications,
            HttpRequestBodyDeltaNotification {
                request_id,
                seq,
                delta: Vec::new().into(),
                done: true,
                error: None,
            },
        )
        .await;
    }

    fn build_headers(headers: Vec<HttpHeader>) -> Result<HeaderMap, JSONRPCErrorError> {
        // Leave headroom for propagation headers and bound pre-transport work.
        const MAX_HEADER_COUNT: usize = 1024;
        const MAX_HEADER_BYTES: usize = 1024 * 1024;
        if headers.len() > MAX_HEADER_COUNT {
            return Err(invalid_params(format!(
                "http/request accepts at most {MAX_HEADER_COUNT} headers"
            )));
        }
        let mut header_map = HeaderMap::new();
        let mut header_bytes = 0usize;
        for header in headers {
            header_bytes = header_bytes
                .saturating_add(header.name.len())
                .saturating_add(header.value.as_bytes().len());
            if header_bytes > MAX_HEADER_BYTES {
                return Err(invalid_params(format!(
                    "http/request header names and values exceed {MAX_HEADER_BYTES} bytes"
                )));
            }
            let name = HeaderName::from_bytes(header.name.as_bytes()).map_err(|error| {
                invalid_params(format!("http/request header name is invalid: {error}"))
            })?;
            let value = HeaderValue::from_bytes(header.value.as_bytes()).map_err(|error| {
                invalid_params(format!(
                    "http/request header value is invalid for {}: {error}",
                    header.name
                ))
            })?;
            header_map
                .try_append(name, value)
                .map_err(|error| invalid_params(format!("http/request header capacity: {error}")))?;
        }
        Ok(header_map)
    }

    fn response_headers(headers: &HeaderMap) -> Result<Vec<HttpHeader>, JSONRPCErrorError> {
        // JSON escaping can expand a byte sixfold. Keep the full header envelope
        // inside the response headroom reserved alongside the base64 body limit.
        let header_bytes = headers.iter().fold(0usize, |total, (name, value)| {
            total
                .saturating_add(name.as_str().len())
                .saturating_add(value.as_bytes().len())
                .saturating_add(64)
        });
        if header_bytes > 128 * 1024 {
            return Err(internal_error(
                "http/request was sent, but response headers exceed the buffered envelope limit"
                    .into(),
            ));
        }
        Ok(headers
            .iter()
            .map(|(name, value)| HttpHeader::from_bytes(name.as_str(), value.as_bytes()))
            .collect())
    }
}

fn log_send_error(method: &Method, error: HttpError) {
    let error = error.without_url();
    let source_chain = error_source_chain(&error);
    tracing::warn!(
        http_method = method.as_str(),
        error_is_timeout = error.is_timeout(),
        error_is_connect = error.is_connect(),
        error = %error,
        error_sources = ?source_chain,
        "http/request send failed"
    );
}

fn error_source_chain(error: &HttpError) -> Option<String> {
    let mut sources = Vec::new();
    let mut source = error.source();
    while let Some(error) = source {
        sources.push(error.to_string());
        source = error.source();
    }
    (!sources.is_empty()).then(|| sources.join(": "))
}

#[cfg(test)]
mod tests {
    use super::HTTP_BODY_FRAGMENT_BYTES;
    use super::HttpRequestBodyDeltaNotification;
    use super::ReqwestHttpRequestRunner;
    use super::RpcNotificationSender;
    use crate::protocol::HTTP_REQUEST_BODY_DELTA_METHOD;
    use crate::rpc::RpcServerOutboundMessage;
    use bytes::Bytes;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    async fn collect_notifications(
        chunks: impl IntoIterator<Item = Result<Bytes, &'static str>>,
    ) -> Vec<HttpRequestBodyDeltaNotification> {
        let (tx, mut rx) = mpsc::channel(1);
        let notifications = RpcNotificationSender::new(tx, CancellationToken::new());
        let (_, deltas) = tokio::join!(
            ReqwestHttpRequestRunner::forward_body(
                "http-test".into(),
                futures::stream::iter(chunks),
                notifications,
            ),
            async {
                let mut deltas = Vec::new();
                while let Some(RpcServerOutboundMessage::Notification(notification)) =
                    rx.recv().await
                {
                    assert_eq!(notification.method, HTTP_REQUEST_BODY_DELTA_METHOD);
                    let delta: HttpRequestBodyDeltaNotification =
                        serde_json::from_value(notification.params.unwrap()).unwrap();
                    assert_eq!(delta.request_id, "http-test");
                    deltas.push(delta);
                }
                deltas
            },
        );
        deltas
    }

    #[tokio::test]
    async fn empty_body_chunks_do_not_create_notifications_or_sequence_gaps() {
        let chunk = Bytes::from(vec![42; HTTP_BODY_FRAGMENT_BYTES + 1]);
        let deltas = collect_notifications([
            Ok(Bytes::new()),
            Ok(chunk.clone()),
            Ok(Bytes::new()),
        ])
        .await;

        assert_eq!(deltas.len(), 3);
        for (index, (delta, expected)) in deltas[..2]
            .iter()
            .zip([&chunk[..HTTP_BODY_FRAGMENT_BYTES], &chunk[HTTP_BODY_FRAGMENT_BYTES..]])
            .enumerate()
        {
            assert_eq!(delta.seq, index as u64 + 1);
            assert_eq!(delta.delta.0.as_slice(), expected);
            assert!(!delta.done);
            assert_eq!(delta.error, None);
        }
        assert_eq!(deltas[2].seq, 3);
        assert!(deltas[2].done);
        assert!(deltas[2].delta.0.is_empty());
        assert_eq!(deltas[2].error, None);
    }

    #[tokio::test]
    async fn empty_body_chunks_preserve_the_terminal_error() {
        let deltas = collect_notifications([
            Ok(Bytes::new()),
            Err("upstream test error"),
            Ok(Bytes::from_static(b"not delivered after error")),
        ])
        .await;

        assert_eq!(deltas.len(), 1);
        assert_eq!(deltas[0].seq, 1);
        assert!(deltas[0].done);
        assert_eq!(deltas[0].error.as_deref(), Some("upstream test error"));
    }

    #[tokio::test]
    async fn continuous_empty_frames_cooperate_with_cancellation() {
        let (tx, _rx) = mpsc::channel(1);
        let cancellation = CancellationToken::new();
        let notifications = RpcNotificationSender::new(tx, cancellation.clone());
        let cancel = cancellation.clone();
        let cancelling = tokio::spawn(async move {
            tokio::task::yield_now().await;
            cancel.cancel();
        });
        let body = futures::stream::repeat(Ok::<_, &'static str>(Bytes::new()));
        tokio::select! {
            _ = cancellation.cancelled() => {}
            _ = ReqwestHttpRequestRunner::forward_body("http-test".into(), body, notifications) => {
                panic!("endless body unexpectedly finished");
            }
        }
        cancelling.await.unwrap();
    }

    #[tokio::test]
    async fn notification_channel_close_stops_upstream_polling() {
        let (tx, rx) = mpsc::channel(1);
        drop(rx);
        let notifications = RpcNotificationSender::new(tx, CancellationToken::new());
        let mut polls = 0;
        let body = futures::stream::poll_fn(|_| {
            polls += 1;
            std::task::Poll::Ready(Some(Ok::<_, &'static str>(Bytes::from_static(b"body"))))
        });

        ReqwestHttpRequestRunner::forward_body("http-test".into(), body, notifications).await;
        assert_eq!(polls, 1);
    }
}
