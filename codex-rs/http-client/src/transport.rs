use crate::RetryAfter;
use crate::error::ConnectionError;
use crate::error::TransportError;
use crate::request::Request;
use crate::request::Response;
use bytes::Bytes;
use futures::StreamExt;
use http::StatusCode;
use http::header::IF_NONE_MATCH;
use std::time::Instant;
use tokio::time::Instant as TokioInstant;

const ERROR_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

mod timing;

// Preserve the transport target used by state log filters.
const TRACE_TARGET: &str = module_path!();

use timing::record_response_header_time;
pub use timing::{
    TransportIntervalObservation, TransportIntervalObserver, TransportIntervalOutcome, TransportObserverHealth,
    TransportTiming, TransportTimingHandoff, capture_transport_timing,
    capture_transport_timing_observed, capture_transport_timing_with_health,
    current_transport_interval_observer, current_transport_timing, observe_transport_interval,
    record_first_response_body_byte, transport_observer_health_diagnostics, with_transport_timing,
};
pub(crate) use timing::{
    TransportPreparationPhase, record_headers_received, record_send_started, record_timing,
};

/// Collect a bounded diagnostic prefix under one deadline. Failure headers
/// remain authoritative when body delivery stalls or exceeds the byte limit.
pub async fn collect_error_body(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
) -> Option<String> {
    collect_error_body_before(stream, None).await
}

async fn collect_error_body_before(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
    request_deadline: Option<TokioInstant>,
) -> Option<String> {
    tokio::pin!(stream);
    let cap = TokioInstant::now() + ERROR_BODY_TIMEOUT;
    let deadline = request_deadline.map_or(cap, |deadline| cap.min(deadline));
    let mut body = Vec::new();
    let reason = loop {
        if tokio::time::Instant::now() >= deadline {
            break "diagnostic deadline reached";
        }
        match tokio::time::timeout_at(deadline, stream.next()).await {
            Ok(Some(Ok(chunk))) => {
                let remaining = MAX_ERROR_BODY_BYTES - body.len();
                body.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                // Exactly at the limit can still be a complete diagnostic.
                if chunk.len() > remaining {
                    break "diagnostic byte limit reached";
                }
            }
            Ok(None) => return Some(String::from_utf8_lossy(&body).into_owned()),
            Ok(Some(Err(error))) => {
                break if error.is_timeout() {
                    "response body deadline reached"
                } else {
                    "body read failed"
                };
            }
            Err(_) => break "diagnostic deadline reached",
        }
    };
    Some(format!(
        "{}\n[HTTP error body incomplete: {reason}]",
        String::from_utf8_lossy(&body)
    ))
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

    /// Pass the operation cutoff into the transport as well as the caller's
    /// cancellation timer. Transports that can already see response headers
    /// can preserve the HTTP error when its diagnostic body misses the cutoff.
    fn execute_with_deadline(
        &self,
        req: Request,
        _deadline: TokioInstant,
        observed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> impl std::future::Future<Output = Result<Response, TransportError>> + Send {
        async move {
            match observed {
                Some(flag) => self.execute_with_dispatch_observation(req, flag).await,
                None => self.execute(req).await,
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReqwestTransport {
    client: crate::RouteAwareClientPool,
}

impl ReqwestTransport {
    /// Keeps route selection at dispatch, including each redirect hop.
    pub fn from_client_pool(pool: crate::RouteAwareClientPool) -> Self {
        Self { client: pool }
    }

    async fn send(
        &self,
        req: Request,
        operation_deadline: Option<TokioInstant>,
    ) -> Result<(crate::HttpResponse, Option<TokioInstant>), TransportError> {
        let timeout = req.timeout.or_else(|| self.client.configured_timeout());
        let deadline = timeout
            .and_then(|timeout| TokioInstant::now().checked_add(timeout))
            .into_iter()
            .chain(operation_deadline)
            .min();
        let expired = || deadline.is_some_and(|cutoff| TokioInstant::now() >= cutoff);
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
        let prepared = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, prepare)
                .await
                .ok()
                .flatten(),
            None => prepare.await,
        };
        let (method, url, prepared) = match prepared {
            Some(prepared) => prepared?,
            None => return Err(TransportError::Timeout),
        };

        let start = Instant::now();
        let mut builder = self.client.request(method, url).headers(prepared.headers);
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
            .send_tracking_initial_connect(None, &mut initial_request_not_sent)
            .await;
        let response = response.map_err(|error| match error {
                crate::RouteAwareRequestError::Request(error) => {
                    Self::map_error_with_initial_connect(error, initial_request_not_sent)
                }
                crate::RouteAwareRequestError::Timeout => TransportError::Timeout,
                crate::RouteAwareRequestError::Route(crate::RouteAwareClientPoolError::Resolve(error)) => {
                    TransportError::Build(error.to_string())
                }
                error => TransportError::Build(format!(
                    "HTTP routing failed: {}",
                    error.safe_category()
                )),
            })?;
        // Both observations refer to the final response, not an intermediate hop.
        record_response_header_time(start);
        Ok((response, deadline))
    }

    fn map_error(err: reqwest::Error) -> TransportError {
        // Body errors are after dispatch and cannot prove the request was unsent.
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

impl ReqwestTransport {
    async fn execute_before(
        &self,
        req: Request,
        operation_deadline: Option<TokioInstant>,
    ) -> Result<Response, TransportError> {
        let accepts_not_modified = req.headers.contains_key(IF_NONE_MATCH);
        let max_response_bytes = req.max_response_bytes;
        let url = req.url.clone();
        let (resp, deadline) = self.send(req, operation_deadline).await?;
        let status = resp.status();
        let headers = resp.headers().clone();
        if !(status.is_success() || status == StatusCode::NOT_MODIFIED && accepts_not_modified) {
            let retry_after = RetryAfter::from_headers(&headers);
            let body = collect_error_body_before(resp.bytes_stream(), deadline).await;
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
}

impl HttpTransport for ReqwestTransport {
    async fn execute_with_dispatch_observation(
        &self,
        req: Request,
        observed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<Response, TransportError> {
        crate::dispatch::DISPATCH_ATTEMPT
            .scope(observed, self.execute(req))
            .await
    }

    async fn execute_with_deadline(
        &self,
        req: Request,
        deadline: TokioInstant,
        observed: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    ) -> Result<Response, TransportError> {
        let execute = self.execute_before(req, Some(deadline));
        match observed {
            Some(flag) => crate::dispatch::DISPATCH_ATTEMPT.scope(flag, execute).await,
            None => execute.await,
        }
    }

    async fn execute(&self, req: Request) -> Result<Response, TransportError> {
        self.execute_before(req, None).await
    }
}

