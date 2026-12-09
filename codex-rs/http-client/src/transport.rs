use crate::RetryAfter;
use crate::client::HttpClient;
use crate::error::ConnectionError;
use crate::error::TransportError;
use crate::request::Request;
use crate::request::RequestBody;
use crate::request::Response;
use bytes::Bytes;
use futures::StreamExt;
use futures::stream::BoxStream;
use http::HeaderMap;
use http::StatusCode;
use http::header::IF_NONE_MATCH;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;
use tokio::time::Instant as TokioInstant;
use tracing::Level;
use tracing::enabled;
use tracing::trace;

pub type ByteStream = BoxStream<'static, Result<Bytes, TransportError>>;

const ERROR_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

tokio::task_local! {
    static TRANSPORT_TIMING: TransportTimingContext;
}

/// A real connector-owned interval. Application send/header/body awaits are
/// not isolated socket transfer, TCP RTT, DNS, or TLS evidence.
#[derive(Clone, Copy, Debug)]
pub struct TransportIntervalObservation {
    pub phase: &'static str,
    pub started_at: std::time::Instant,
    pub completed_at: std::time::Instant,
    pub wire_bytes: Option<u64>,
    /// Static source label only; never a URL, header or payload.
    pub provenance: &'static str,
    /// Process-local connector identity; socket traffic is not request-exclusive.
    pub connection_id: Option<u64>,
    pub connection_scoped: bool,
    pub outcome: &'static str,
}

pub type TransportIntervalObserver = std::sync::Arc<
    dyn Fn(TransportIntervalObservation) + Send + Sync,
>;

/// Delivery health is separate from the interval observer and may be retained
/// by request diagnostics without extending the observer's lifetime.
pub use reqwest::kd4_timing::ObserverHealth as TransportObserverHealth;

/// Content-free coverage of callbacks only; this does not attest to all
/// transport operations, request delivery, or provider execution.
pub fn transport_observer_health_diagnostics(health: &TransportObserverHealth) -> serde_json::Value {
    fn scope(counts: reqwest::kd4_timing::DeliveryCounts, closed: bool) -> serde_json::Value {
        let saturated = [counts.expected, counts.delivered, counts.panicked,
            counts.unwind_suppressed, counts.expired, counts.pending_intervals]
            .contains(&u32::MAX);
        let coverage = if saturated {
            "counter_saturated"
        } else if counts.panicked != 0 || counts.unwind_suppressed != 0 || counts.expired != 0 {
            "delivery_lost"
        } else if !closed || counts.pending_intervals != 0 || counts.expected != counts.delivered {
            "unsettled"
        } else if counts.expected == 0 {
            "not_observed"
        } else {
            "observed_deliveries_complete"
        };
        serde_json::json!({
            "coverage": coverage,
            "expected": counts.expected, "delivered": counts.delivered,
            "panicked": counts.panicked, "unwindSuppressed": counts.unwind_suppressed,
            "expired": counts.expired, "pendingIntervals": counts.pending_intervals,
        })
    }

    let snapshot = health.snapshot();
    let closed = snapshot.closed_at.is_some();
    serde_json::json!({
        "windowClosed": closed,
        "windowDurationUs": snapshot.closed_at.and_then(|end| end.checked_duration_since(snapshot.started_at))
            .and_then(|duration| u64::try_from(duration.as_micros()).ok()),
        "request": scope(snapshot.request, closed),
        "connection": scope(snapshot.connection, closed),
    })
}

struct ConnectorObservationWindow(Arc<TransportObserverHealth>);

impl Drop for ConnectorObservationWindow {
    fn drop(&mut self) {
        self.0.close();
    }
}

struct TransportTimingContext {
    timing: std::cell::Cell<TransportTiming>,
    preparation: Arc<Mutex<[Option<Duration>; 2]>>,
    interval_observer: Option<TransportIntervalObserver>,
    connector_observer: Option<reqwest::kd4_timing::Observer>,
}

impl TransportTimingContext {
    fn new(
        interval_observer: Option<TransportIntervalObserver>,
        window: Option<ConnectorObservationWindow>,
    ) -> Self {
        let connector_observer = interval_observer.as_ref().map(|observer| {
            let observer = observer.clone();
            std::sync::Arc::new(move |event: reqwest::kd4_timing::Event| {
                // Close only when the last callback owner (including a
                // returned body or timing handoff) actually releases it.
                let _window = &window;
                observer(TransportIntervalObservation { phase: event.phase,
                    started_at: event.started_at, completed_at: event.completed_at,
                    wire_bytes: event.wire_bytes, provenance: "kd4_transport_fork_v1",
                    connection_id: Some(event.connection_id),
                    connection_scoped: event.connection_scoped, outcome: event.outcome });
            }) as reqwest::kd4_timing::Observer
        });
        Self {
            timing: std::cell::Cell::new(TransportTiming::default()),
            preparation: Arc::default(),
            interval_observer,
            connector_observer,
        }
    }

    fn snapshot(&self) -> TransportTiming {
        let mut timing = self.timing.get();
        let preparation = self
            .preparation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(duration) = preparation[TransportPreparationPhase::ProxyResolution as usize] {
            add_duration(&mut timing.proxy_resolution, duration);
        }
        if let Some(duration) = preparation[TransportPreparationPhase::ClientPoolSelection as usize]
        {
            add_duration(&mut timing.client_pool_selection, duration);
        }
        timing
    }

    fn snapshot_for_handoff(&self) -> Self {
        Self {
            timing: std::cell::Cell::new(self.snapshot()),
            preparation: Arc::default(),
            interval_observer: self.interval_observer.clone(),
            connector_observer: self.connector_observer.clone(),
        }
    }
}

fn add_duration(total: &mut Option<Duration>, duration: Duration) {
    *total = Some(total.unwrap_or_default().saturating_add(duration));
}

#[derive(Clone, Copy)]
pub(crate) enum TransportPreparationPhase {
    ProxyResolution,
    ClientPoolSelection,
}

impl TransportPreparationPhase {
    pub(crate) fn start(self) -> TransportPreparationGuard {
        let active = TRANSPORT_TIMING
            .try_with(|context| (context.preparation.clone(), Instant::now()))
            .ok();
        TransportPreparationGuard {
            phase: self,
            active,
            outcome: "cancelled",
        }
    }
}

/// Holds the originating accumulator even when dropped outside the task-local
/// scope. A phase is absent rather than zero when it never started.
pub(crate) struct TransportPreparationGuard {
    phase: TransportPreparationPhase,
    active: Option<(Arc<Mutex<[Option<Duration>; 2]>>, Instant)>,
    outcome: &'static str,
}

impl TransportPreparationGuard {
    pub(crate) async fn observe<T, E>(
        mut self,
        future: impl std::future::Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let result = future.await;
        self.outcome = if result.is_ok() { "success" } else { "error" };
        result
    }
}

impl Drop for TransportPreparationGuard {
    fn drop(&mut self) {
        let Some((preparation, started_at)) = self.active.take() else {
            return;
        };
        let elapsed = started_at.elapsed();
        add_duration(
            &mut preparation
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)[self.phase as usize],
            elapsed,
        );
        let phase = match self.phase {
            TransportPreparationPhase::ProxyResolution => "proxy_resolution",
            TransportPreparationPhase::ClientPoolSelection => "client_pool_selection",
        };
        tracing::trace!(
            event.name = "codex.http.route_preparation",
            phase,
            duration_us = elapsed.as_micros() as u64,
            outcome = self.outcome,
        );
    }
}

/// Retain this handle before moving I/O to another task/thread or returning a
/// body stream. It remains bound to the originating physical retry attempt.
/// Do not reuse it for later requests or unrelated pooled-connection traffic.
pub fn current_transport_interval_observer() -> Option<TransportIntervalObserver> {
    TRANSPORT_TIMING.try_with(|context| context.interval_observer.clone()).ok().flatten()
}

pub fn observe_transport_interval(observation: TransportIntervalObservation) {
    if let Some(observer) = current_transport_interval_observer() { observer(observation); }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TransportTiming {
    /// Concrete reqwest handoff, not proof of a socket write or provider receipt.
    pub send_started_at: Option<std::time::Instant>,
    pub response_headers_at: Option<std::time::Instant>,
    /// First nonempty raw response-body chunk, before SSE framing/decoding.
    pub first_response_body_byte_at: Option<std::time::Instant>,
    pub response_headers: Option<std::time::Duration>,
    pub proxy_resolution: Option<std::time::Duration>,
    pub client_pool_selection: Option<std::time::Duration>,
    /// The routed connect failed before sending the initial HTTP request.
    /// A failed connection after a redirect does not establish this.
    pub initial_request_not_sent: bool,
}

/// Captures send-to-headers latency from the concrete transport, excluding auth,
/// request encoding and response body reads. This cumulative interval includes
/// route selection, redirects, connection setup and upload; it is not a DNS, TCP or TLS measurement.
/// The task-local scope isolates concurrent requests and is dropped on cancellation.
pub async fn capture_transport_timing<F: std::future::Future>(
    future: F,
) -> (F::Output, TransportTiming) {
    capture_transport_timing_observed(future, None).await
}

pub async fn capture_transport_timing_observed<F: std::future::Future>(
    future: F, observer: Option<TransportIntervalObserver>,
) -> (F::Output, TransportTiming) {
    capture_transport_timing_with_health(future, observer, None).await
}

/// Captures the existing transport observation scope with a caller-owned
/// delivery health window. The returned timing and transport result are
/// independent of that window's delivery status.
pub async fn capture_transport_timing_with_health<F: std::future::Future>(
    future: F,
    observer: Option<TransportIntervalObserver>,
    health: Option<Arc<TransportObserverHealth>>,
) -> (F::Output, TransportTiming) {
    let window = health.as_ref().map(|health| ConnectorObservationWindow(Arc::clone(health)));
    let context = TransportTimingContext::new(observer, window);
    let connector = context.connector_observer.as_ref().map(|observer| {
        match health.as_ref() {
            Some(health) => reqwest::kd4_timing::request_with_health(observer, health),
            None => reqwest::kd4_timing::request(observer),
        }
    });
    reqwest::kd4_timing::scope(connector, TRANSPORT_TIMING
        .scope(
            context,
            async move {
                let result = future.await;
                (result, TRANSPORT_TIMING.with(TransportTimingContext::snapshot))
            },
        )).await
}

fn record_response_header_time(started_at: Instant) {
    let completed_at = Instant::now();
    let duration = completed_at.saturating_duration_since(started_at);
    record_timing(|timing| {
        timing.response_headers_at = Some(completed_at);
        timing.response_headers = Some(duration);
    });
    tracing::debug!(
        event.name = "codex.http.send_to_response_headers",
        duration_us = duration.as_micros() as u64,
        provenance = "transport_send_to_response_headers",
    );
}

pub(crate) fn record_timing(update: impl FnOnce(&mut TransportTiming)) {
    let _ = TRANSPORT_TIMING.try_with(|slot| {
        let mut timing = slot.timing.get();
        update(&mut timing);
        slot.timing.set(timing);
    });
}

pub(crate) fn record_send_started() {
    record_timing(|timing| {
        timing
            .send_started_at
            .get_or_insert_with(std::time::Instant::now);
    });
}

pub(crate) fn record_headers_received() {
    record_timing(|timing| {
        timing
            .response_headers_at
            .get_or_insert_with(std::time::Instant::now);
    });
}

/// Same-task scalar observations only: no locks, atomics, logging, or IO.
pub fn record_first_response_body_byte() {
    record_timing(|timing| {
        timing
            .first_response_body_byte_at
            .get_or_insert_with(std::time::Instant::now);
    });
}

pub fn current_transport_timing() -> TransportTiming {
    TRANSPORT_TIMING
        .try_with(TransportTimingContext::snapshot)
        .unwrap_or_default()
}

/// A snapshot transferred from the request that produced a stream to its owner.
pub struct TransportTimingHandoff(TransportTimingContext);

impl TransportTimingHandoff {
    /// Capture before leaving the originating request's timing scope.
    pub fn capture() -> Self {
        Self(
            TRANSPORT_TIMING
                .try_with(TransportTimingContext::snapshot_for_handoff)
                .unwrap_or_else(|_| TransportTimingContext::new(None, None)),
        )
    }

    /// Install the captured timing and observer for the consumer future.
    pub fn scope<F: std::future::Future>(self, future: F) -> impl std::future::Future<Output = F::Output> {
        TRANSPORT_TIMING.scope(self.0, future)
    }
}

/// Copies the active request's timing snapshot and observer into a future
/// before handing it to another task. Subsequent scalar updates are local to
/// the wrapped task. Without an active request timing scope, it starts empty.
pub fn with_transport_timing<F: std::future::Future>(
    future: F,
) -> impl std::future::Future<Output = F::Output> {
    TransportTimingHandoff::capture().scope(future)
}

/// Collect a bounded diagnostic prefix under one deadline. Failure headers
/// remain authoritative when body delivery stalls or exceeds the byte limit.
pub async fn collect_error_body(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
) -> Option<String> {
    tokio::pin!(stream);
    let deadline = tokio::time::Instant::now() + ERROR_BODY_TIMEOUT;
    let mut body = Vec::new();
    loop {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                let remaining = MAX_ERROR_BODY_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if body.len() == MAX_ERROR_BODY_BYTES {
                    break;
                }
            }
            Ok(None) => return Some(String::from_utf8_lossy(&body).into_owned()),
            // Preserve the existing unavailable-body contract on transport errors.
            Ok(Some(Err(_))) => return None,
            Err(_) => break,
        }
    }
    Some(format!(
        "{}\n[HTTP error body incomplete: diagnostic limit reached]",
        String::from_utf8_lossy(&body)
    ))
}

pub struct StreamResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub bytes: ByteStream,
}

async fn collect_success_body(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
    limit: usize,
) -> Result<Bytes, TransportError> {
    collect_response_body(stream, limit).await.map(Bytes::from)
}

/// Collect a decoded response without retaining more than `limit` body bytes.
/// On overflow the remaining stream is dropped, never drained or retried.
pub async fn collect_response_body(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
    limit: usize,
) -> Result<Vec<u8>, TransportError> {
    tokio::pin!(stream);
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(ReqwestTransport::map_error)?;
        if chunk.len() > limit.saturating_sub(body.len()) {
            return Err(TransportError::ResponseTooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub trait HttpTransport: Send + Sync {
    fn execute(
        &self,
        req: Request,
    ) -> impl std::future::Future<Output = Result<Response, TransportError>> + Send;
    /// Record whether dispatch could have begun if this future is dropped.
    /// Transports without a narrower boundary conservatively mark entry.
    fn execute_with_dispatch_observation(
        &self,
        req: Request,
        observed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> impl std::future::Future<Output = Result<Response, TransportError>> + Send {
        async move {
            observed.store(true, std::sync::atomic::Ordering::Relaxed);
            self.execute(req).await
        }
    }

    fn stream(
        &self,
        req: Request,
    ) -> impl std::future::Future<Output = Result<StreamResponse, TransportError>> + Send;

    /// The outer result reports expiry before headers; implementations that
    /// collect error diagnostics must stop that deadline at header receipt.
    fn stream_with_header_timeout(
        &self,
        req: Request,
        timeout: std::time::Duration,
    ) -> impl std::future::Future<Output = Result<Result<StreamResponse, TransportError>, tokio::time::error::Elapsed>> + Send {
        tokio::time::timeout(timeout, self.stream(req))
    }

    /// Observe whether a timeout could have happened after dispatch began.
    /// Transports without a narrower boundary must conservatively mark entry.
    fn stream_with_header_timeout_and_dispatch_observation(
        &self,
        req: Request,
        timeout: Duration,
        observed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> impl std::future::Future<Output = Result<Result<StreamResponse, TransportError>, tokio::time::error::Elapsed>> + Send {
        async move {
            observed.store(true, std::sync::atomic::Ordering::Relaxed);
            self.stream_with_header_timeout(req, timeout).await
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReqwestTransport {
    client: TransportClient,
}

#[derive(Clone, Debug)]
enum TransportClient {
    Fixed(HttpClient),
    Routed(Box<crate::RouteAwareClientPool>),
}

impl ReqwestTransport {
    async fn finish_stream_response(
        url: String,
        resp: crate::HttpResponse,
    ) -> Result<StreamResponse, TransportError> {
        let status = resp.status();
        let headers = resp.headers().clone();
        if !status.is_success() {
            let retry_after = RetryAfter::from_headers(&headers);
            let body = collect_error_body(resp.bytes_stream()).await;
            return Err(TransportError::Http {
                status,
                url: Some(url),
                headers: Some(headers),
                body,
                retry_after,
            });
        }
        let stream = resp
            .bytes_stream()
            .map({
                // Only this body retains its initiating observer. Pooled sockets
                // and driver tasks hold weak references and cannot retain turns.
                let observer = TRANSPORT_TIMING.try_with(|context| context.connector_observer.clone()).ok().flatten();
                move |result| {
                    let _keep_until_body_drop = &observer;
                    result.map_err(Self::map_error)
                }
            });
        Ok(StreamResponse {
            status,
            headers,
            bytes: Box::pin(stream),
        })
    }

    pub fn new(client: reqwest::Client) -> Self {
        Self {
            client: TransportClient::Fixed(HttpClient::new(client)),
        }
    }

    pub fn from_http_client(client: HttpClient) -> Self {
        Self {
            client: TransportClient::Fixed(client),
        }
    }

    /// Keeps route selection at dispatch, including each redirect hop.
    pub fn from_client_pool(pool: crate::RouteAwareClientPool) -> Self {
        Self {
            client: TransportClient::Routed(Box::new(pool)),
        }
    }

    async fn send(
        &self,
        req: Request,
        header_deadline: Option<TokioInstant>,
    ) -> Result<crate::HttpResponse, TransportError> {
        let timeout = req.timeout.or_else(|| match &self.client {
            TransportClient::Fixed(_) => None,
            TransportClient::Routed(pool) => pool.configured_timeout(),
        });
        let deadline = timeout.and_then(|timeout| TokioInstant::now().checked_add(timeout));
        let request_preparation_deadline =
            deadline.filter(|request| header_deadline.is_none_or(|header| *request < header));
        let preparation_deadline = request_preparation_deadline.or(header_deadline);
        let expired = || preparation_deadline.is_some_and(|cutoff| TokioInstant::now() >= cutoff);
        let prepare = async {
            // Tokio's timer polls this future first, including on expiry.
            if expired() {
                return None;
            }
            let prepared = req
                .prepare_for_send_async()
                .await
                .map_err(TransportError::Build);
            (!expired()).then_some(prepared)
        };
        let prepared = match request_preparation_deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, prepare)
                .await
                .ok()
                .flatten(),
            None => prepare.await,
        };
        let (method, url, prepared) = match prepared {
            Some(prepared) => prepared?,
            // The header-only timer is outside send; preserve its distinct
            // Elapsed error instead of returning a whole-request timeout.
            None if request_preparation_deadline.is_none() => return std::future::pending().await,
            None => return Err(TransportError::Timeout),
        };

        let start = Instant::now();
        let response = match &self.client {
            TransportClient::Fixed(client) => {
                let mut builder = client.request(method, &url).headers(prepared.headers);
                if let Some(timeout) = timeout {
                    builder = builder.timeout(timeout);
                }
                if let Some(body) = prepared.body {
                    builder = builder.body(body);
                }
                builder
                    .send_admitted(deadline)
                    .await
                    .map_err(|error| match error {
                        crate::RouteAwareRequestError::Request(error) => Self::map_error(error),
                        crate::RouteAwareRequestError::Timeout => TransportError::Timeout,
                        crate::RouteAwareRequestError::Build(error) => TransportError::Build(error),
                        error => TransportError::Build(format!(
                            "HTTP routing failed: {}",
                            error.safe_category()
                        )),
                    })?
            }
            TransportClient::Routed(pool) => {
                let mut builder = pool.request(method, url).headers(prepared.headers);
                if let Some(timeout) = timeout {
                    builder = builder.timeout(timeout);
                }
                if let Some(deadline) = deadline {
                    builder = builder.deadline(deadline);
                }
                if let Some(body) = prepared.body {
                    builder = builder.body(body);
                }
                let mut initial_request_not_sent = false;
                let response = builder
                    .send_tracking_initial_connect(header_deadline, &mut initial_request_not_sent)
                    .await;
                // Route preparation observes this cutoff too. Keep expiry of
                // the header budget distinct from a shorter request timeout.
                if matches!(&response, Err(crate::RouteAwareRequestError::Timeout))
                    && request_preparation_deadline.is_none()
                    && expired()
                {
                    return std::future::pending().await;
                }
                response.map_err(|error| match error {
                        crate::RouteAwareRequestError::Request(error) => {
                            Self::map_error_with_initial_connect(error, initial_request_not_sent)
                        }
                        crate::RouteAwareRequestError::Timeout => TransportError::Timeout,
                        error => TransportError::Build(format!(
                            "HTTP routing failed: {}",
                            error.safe_category()
                        )),
                    })?
            }
        };
        // Both observations refer to the final response, not an intermediate hop.
        record_response_header_time(start);
        Ok(response)
    }

    fn map_error(err: reqwest::Error) -> TransportError {
        // Fixed clients may follow redirects internally, and body errors are
        // after dispatch. Neither proves the original request was unsent.
        Self::map_error_with_initial_connect(err, false)
    }

    fn map_error_with_initial_connect(
        err: reqwest::Error,
        initial_request_not_sent: bool,
    ) -> TransportError {
        if err.is_builder() || is_permanent_connection_error(&err) {
            TransportError::Build(format!(
                "permanent transport configuration failure: {:#}",
                err.without_url()
            ))
        } else if err.is_connect() {
            TransportError::Connection(ConnectionError::new(
                err.without_url(),
                initial_request_not_sent,
            ))
        } else if err.is_timeout() {
            TransportError::Timeout
        } else {
            TransportError::Network(err.without_url().to_string())
        }
    }

    fn trace_request(&self, req: &Request) {
        if let TransportClient::Fixed(client) = &self.client
            && client.request_logging_enabled()
            && enabled!(Level::TRACE)
        {
            trace!(
                "{} to {}: {}",
                req.method,
                req.url,
                request_body_for_trace(req)
            );
        }
    }
}

/// Recognize configuration and certificate failures without treating transient
/// socket errors or remote TLS alerts as permanent network failures.
pub fn is_permanent_connection_error(mut error: &(dyn std::error::Error + 'static)) -> bool {
    loop {
        if error.downcast_ref::<rustls::Error>().is_some_and(|error| {
            matches!(
                error,
                rustls::Error::InvalidCertificate(_)
                    | rustls::Error::NoCertificatesPresented
                    | rustls::Error::UnsupportedNameType
                    | rustls::Error::PeerIncompatible(_)
                    | rustls::Error::InvalidCertRevocationList(_)
                    | rustls::Error::InconsistentKeys(_)
                    | rustls::Error::BadMaxFragmentSize
                    | rustls::Error::NoApplicationProtocol
            )
        }) || error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::InvalidInput)
        {
            return true;
        }
        // io::Error::source can delegate to the wrapped error's source, skipping
        // the typed TLS error itself. Inspect its payload before walking on.
        let source = error
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .map(|inner| inner as &(dyn std::error::Error + 'static))
            .or_else(|| error.source());
        let Some(source) = source else { return false };
        error = source;
    }
}

fn request_body_for_trace(req: &Request) -> String {
    match req.body.as_ref() {
        Some(RequestBody::Json(_)) => "<JSON body: not yet encoded>".to_string(),
        Some(RequestBody::EncodedJson(body)) => {
            format!("<encoded JSON body: {} bytes>", body.as_bytes().len())
        }
        Some(RequestBody::Raw(body)) => format!("<raw body: {} bytes>", body.len()),
        Some(RequestBody::InvalidJson(_)) => "<invalid JSON body>".to_string(),
        None => String::new(),
    }
}

impl HttpTransport for ReqwestTransport {
    async fn execute_with_dispatch_observation(
        &self,
        req: Request,
        observed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Response, TransportError> {
        crate::dispatch::DISPATCH_ATTEMPT.scope(observed, self.execute(req)).await
    }

    async fn execute(&self, req: Request) -> Result<Response, TransportError> {
        self.trace_request(&req);

        let accepts_not_modified = req.headers.contains_key(IF_NONE_MATCH);
        let max_response_bytes = req.max_response_bytes;
        let url = req.url.clone();
        let resp = self.send(req, None).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !(status.is_success() || status == StatusCode::NOT_MODIFIED && accepts_not_modified) {
            let retry_after = RetryAfter::from_headers(&headers);
            let body = collect_error_body(resp.bytes_stream()).await;
            return Err(TransportError::Http {
                status,
                url: Some(url),
                headers: Some(headers),
                body,
                retry_after,
            });
        }
        let bytes = if let Some(limit) = max_response_bytes {
            if resp
                .content_length()
                .is_some_and(|length| length > limit as u64)
            {
                return Err(TransportError::ResponseTooLarge { limit });
            }
            collect_success_body(resp.bytes_stream(), limit).await?
        } else {
            resp.bytes().await.map_err(Self::map_error)?
        };
        Ok(Response {
            status,
            headers,
            body: bytes,
        })
    }

    async fn stream_with_header_timeout_and_dispatch_observation(
        &self,
        req: Request,
        timeout: Duration,
        observed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Result<StreamResponse, TransportError>, tokio::time::error::Elapsed> {
        crate::dispatch::DISPATCH_ATTEMPT
            .scope(observed, self.stream_with_header_timeout(req, timeout))
            .await
    }

    async fn stream(&self, req: Request) -> Result<StreamResponse, TransportError> {
        self.trace_request(&req);

        let url = req.url.clone();
        let resp = self.send(req, None).await?;
        Self::finish_stream_response(url, resp).await
    }

    async fn stream_with_header_timeout(
        &self,
        req: Request,
        timeout: std::time::Duration,
    ) -> Result<Result<StreamResponse, TransportError>, tokio::time::error::Elapsed> {
        self.trace_request(&req);
        let url = req.url.clone();
        // Route selection, redirects and dispatch are bounded until headers.
        // Once received, status/advice survive the independent diagnostic wait.
        let response = match TokioInstant::now().checked_add(timeout) {
            Some(deadline) => tokio::time::timeout_at(deadline, self.send(req, Some(deadline)))
                .await?,
            None => self.send(req, None).await,
        };
        Ok(match response {
            Ok(response) => Self::finish_stream_response(url, response).await,
            Err(error) => Err(error),
        })
    }
}

