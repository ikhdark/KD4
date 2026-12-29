//! Owns telemetry for each HTTP request attempt under the shared retry loop.

use std::future::Future;
use std::sync::Arc;

use codex_http_client::Request;
use codex_http_client::RequestTelemetry;
use codex_http_client::Response;
use codex_http_client::TransportError;
use codex_http_client::run_with_retry_non_idempotent;
use codex_http_client::run_with_retry_until;
use http::StatusCode;
use tokio::time::Instant;

fn http_status(err: &TransportError) -> Option<StatusCode> {
    match err {
        TransportError::Http { status, .. } => Some(*status),
        _ => None,
    }
}

pub(crate) async fn run_with_request_telemetry<Fut>(
    telemetry: Option<Arc<dyn RequestTelemetry>>,
    make_request: impl FnMut() -> Request,
    send: impl Fn(Request) -> Fut,
    deadline: Instant,
) -> Result<Response, TransportError>
where
    Fut: Future<Output = Result<Response, TransportError>>,
{
    run_with_retry_until(
        make_request,
        |request, attempt| observe_attempt(telemetry.as_deref(), attempt, send(request)),
        deadline,
    )
    .await
}

pub(crate) async fn run_with_request_telemetry_non_idempotent<Fut>(
    telemetry: Option<Arc<dyn RequestTelemetry>>,
    make_request: impl FnMut() -> Request,
    send: impl Fn(Request) -> Fut,
) -> Result<Response, TransportError>
where
    Fut: Future<Output = Result<Response, TransportError>>,
{
    run_with_retry_non_idempotent(make_request, |request, attempt| {
        observe_attempt(telemetry.as_deref(), attempt, send(request))
    })
    .await
}

async fn observe_attempt(
    telemetry: Option<&dyn RequestTelemetry>,
    attempt: u64,
    send: impl Future<Output = Result<Response, TransportError>>,
) -> Result<Response, TransportError> {
    let Some(telemetry) = telemetry else {
        return send.await;
    };
    /// Reports an attempt that is dropped while it is pending.
    struct Pending<'a> {
        telemetry: Option<&'a dyn RequestTelemetry>,
        attempt: u64,
        started: Instant,
    }
    impl Drop for Pending<'_> {
        fn drop(&mut self) {
            if let Some(telemetry) = self.telemetry {
                telemetry.on_request_cancelled(self.attempt, self.started.elapsed());
            }
        }
    }
    let mut pending = Pending {
        telemetry: Some(telemetry),
        attempt,
        started: Instant::now(),
    };
    let result = send.await;
    let duration = pending.started.elapsed();
    pending.telemetry = None;
    let (status, error) = match &result {
        Ok(response) => (Some(response.status), None),
        Err(error) => (http_status(error), Some(error)),
    };
    telemetry.on_request(attempt, status, error, duration);
    result
}
