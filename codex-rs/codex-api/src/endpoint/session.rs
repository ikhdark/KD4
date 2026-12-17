use crate::auth::SharedAuthProvider;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::telemetry::run_with_request_telemetry;
use crate::telemetry::run_with_request_telemetry_non_idempotent;
use bytes::Bytes;
use codex_client::EncodedJsonBody;
use codex_client::HttpTransport;
use codex_client::Request;
use codex_client::RequestBody;
use codex_client::RequestTelemetry;
use codex_client::Response;
use codex_client::TransportError;
use http::HeaderMap;
use http::Method;
use serde_json::Value;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::instrument;

// Keep ordinary metadata responses inline. Large JSON jobs share one bound so
// endpoint concurrency cannot turn spawn_blocking into an unbounded CPU queue.
const INLINE_JSON_RESPONSE_BYTES: usize = 64 * 1024;
static ENDPOINT_JSON_JOBS: Semaphore = Semaphore::const_new(2);
// A dispatch frame proven to fit this size is encoded in its own short lane, so
// a continuation does not queue behind bulk serialization or response parsing.
// A small job stops once it has produced this much output; anything larger
// still runs under the bulk bound above.
pub(super) const SMALL_JSON_REQUEST_BYTES: usize = INLINE_JSON_RESPONSE_BYTES;
static SMALL_JSON_JOBS: Semaphore = Semaphore::const_new(2);

struct JsonJob<T>(JoinHandle<T>);

impl<T> Drop for JsonJob<T> {
    fn drop(&mut self) {
        // Discard queued work on cancellation. A started blocking task cannot be
        // interrupted, so it must hold admission until it actually returns.
        self.0.abort();
    }
}

pub(super) async fn run_blocking_json<T, F>(prepare: impl FnOnce() -> F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    run_json_job(&ENDPOINT_JSON_JOBS, prepare).await
}

/// Runs work the caller bounds to [`SMALL_JSON_REQUEST_BYTES`] of output. The
/// work reports `None` when its input is larger; the caller then submits it to
/// [`run_blocking_json`].
pub(super) async fn run_small_blocking_json<T, F>(
    prepare: impl FnOnce() -> F,
) -> Result<Option<T>, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<Option<T>, ApiError> + Send + 'static,
{
    run_json_job(&SMALL_JSON_JOBS, prepare).await
}

async fn run_json_job<T, F>(
    jobs: &'static Semaphore,
    prepare: impl FnOnce() -> F,
) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, ApiError> + Send + 'static,
{
    let permit = jobs
        .acquire()
        .await
        .map_err(|_| ApiError::Stream("endpoint JSON semaphore closed".into()))?;
    let work = prepare();
    let mut job = JsonJob(tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    }));
    (&mut job.0)
        .await
        .map_err(|error| ApiError::Stream(format!("endpoint JSON worker failed: {error}")))?
}

pub(super) async fn process_json_response<T: Send + 'static>(
    body: Bytes,
    parse: impl FnOnce(Bytes) -> Result<T, ApiError> + Send + 'static,
) -> Result<T, ApiError> {
    if body.len() <= INLINE_JSON_RESPONSE_BYTES {
        parse(body)
    } else {
        run_blocking_json(move || move || parse(body)).await
    }
}

pub(super) fn search_deadline_before_dispatch() -> ApiError {
    ApiError::ProviderFailure {
        code: Some("search_deadline_exceeded".into()),
        message: "Search deadline expired before a request was dispatched.".into(),
    }
}

fn unknown_dispatch_outcome(error: TransportError, bounded_search: bool) -> ApiError {
    let message = if bounded_search {
        format!("Search may have been dispatched; its outcome is unknown ({error}). Automatic replay was stopped.")
    } else {
        format!("Request outcome is unknown after dispatch ({error}); automatic replay was stopped.")
    };
    ApiError::ProviderFailure {
        code: Some("dispatch_outcome_unknown".into()),
        message,
    }
}

async fn prepare_request(request: Request) -> Result<Request, TransportError> {
    request.into_prepared_async().await.map_err(TransportError::Build)
}

pub(crate) struct EndpointSession<T: HttpTransport> {
    transport: T,
    provider: Provider,
    auth: SharedAuthProvider,
    request_telemetry: Option<Arc<dyn RequestTelemetry>>,
}

impl<T: HttpTransport> EndpointSession<T> {
    pub(crate) fn new(transport: T, provider: Provider, auth: SharedAuthProvider) -> Self {
        Self {
            transport,
            provider,
            auth,
            request_telemetry: None,
        }
    }

    pub(crate) fn with_request_telemetry(
        mut self,
        request: Option<Arc<dyn RequestTelemetry>>,
    ) -> Self {
        self.request_telemetry = request;
        self
    }

    fn make_request(
        &self,
        method: &Method,
        path: &str,
        extra_headers: &HeaderMap,
        body: Option<RequestBody>,
    ) -> Request {
        let mut req = self.provider.build_request(method.clone(), path);
        req.headers.extend(extra_headers.clone());
        if let Some(body) = body {
            req.body = Some(body);
        }
        req
    }

    pub(crate) async fn execute_non_idempotent(
        &self,
        method: Method,
        path: &str,
        extra_headers: HeaderMap,
        body: Option<EncodedJsonBody>,
        max_response_bytes: usize,
    ) -> Result<Response, ApiError> {
        self.execute_non_idempotent_with_deadline(
            method,
            path,
            extra_headers,
            body,
            max_response_bytes,
            None,
        )
        .await
    }

    #[instrument(
        name = "endpoint_session.execute_non_idempotent",
        level = "info",
        skip_all,
        fields(http.method = %method, api.path = path)
    )]
    pub(crate) async fn execute_non_idempotent_with_deadline(
        &self,
        method: Method,
        path: &str,
        extra_headers: HeaderMap,
        body: Option<EncodedJsonBody>,
        max_response_bytes: usize,
        deadline: Option<Instant>,
    ) -> Result<Response, ApiError> {
        let may_have_dispatched = Arc::new(AtomicBool::new(false));
        let execute = async {
            let body = body.map(RequestBody::EncodedJson);
            let mut request = self.make_request(&method, path, &extra_headers, body);
            request.max_response_bytes = Some(max_response_bytes);
            let request = prepare_request(request).await?;
            let make_request = || request.clone();

            run_with_request_telemetry_non_idempotent(
                self.provider.retry.to_policy(),
                self.request_telemetry.clone(),
                make_request,
                |req, _attempt| {
                    let auth = self.auth.clone();
                    let transport = &self.transport;
                    let may_have_dispatched = Arc::clone(&may_have_dispatched);
                    async move {
                        // timeout_at polls its inner future first. Do not start a
                        // fresh attempt if the backoff exhausted the budget.
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            return Err(TransportError::Timeout);
                        }
                        let req = auth.apply_auth(req).await.map_err(TransportError::from)?;
                        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                            return Err(TransportError::Timeout);
                        }
                        let result = codex_client::with_dispatch_guard(auth.dispatch_guard(), async {
                            if let Some(deadline) = deadline {
                                transport
                                    .execute_with_deadline(
                                        req,
                                        deadline,
                                        Some(Arc::clone(&may_have_dispatched)),
                                    )
                                    .await
                            } else {
                                transport.execute(req).await
                            }
                        })
                        .await;
                        if deadline.is_some() && !result.as_ref().is_err_and(|error| {
                            matches!(error, TransportError::Timeout | TransportError::Network(_))
                                || matches!(error, TransportError::Connection(error) if !error.initial_request_not_sent())
                        }) {
                            // An explicit response or a proven pre-dispatch failure
                            // cannot make a subsequent retry wait ambiguous.
                            may_have_dispatched.store(false, Ordering::Relaxed);
                        }
                        result
                    }
                },
            )
            .await
        };

        let response = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, execute)
                .await
                .unwrap_or(Err(TransportError::Timeout)),
            None => execute.await,
        };

        match response {
            Err(TransportError::Timeout)
                if deadline.is_some() && !may_have_dispatched.load(Ordering::Relaxed) =>
            {
                Err(search_deadline_before_dispatch())
            }
            Err(error @ (TransportError::Timeout | TransportError::Network(_))) => {
                Err(unknown_dispatch_outcome(error, deadline.is_some()))
            }
            Err(TransportError::Connection(error)) if !error.initial_request_not_sent() => Err(
                unknown_dispatch_outcome(TransportError::Connection(error), deadline.is_some()),
            ),
            result => Ok(result?),
        }
    }

    #[instrument(
        name = "endpoint_session.execute_with",
        level = "info",
        skip_all,
        fields(http.method = %method, api.path = path)
    )]
    pub(crate) async fn execute_with<C>(
        &self,
        method: Method,
        path: &str,
        extra_headers: HeaderMap,
        body: Option<Value>,
        deadline: Option<Instant>,
        configure: C,
    ) -> Result<Response, ApiError>
    where
        C: Fn(&mut Request),
    {
        self.execute_body_with(
            method,
            path,
            extra_headers,
            body.map(RequestBody::Json),
            deadline,
            configure,
        )
        .await
    }

    async fn execute_body_with<C>(
        &self,
        method: Method,
        path: &str,
        extra_headers: HeaderMap,
        body: Option<RequestBody>,
        deadline: Option<Instant>,
        configure: C,
    ) -> Result<Response, ApiError>
    where
        C: Fn(&mut Request),
    {
        let mut request = self.make_request(&method, path, &extra_headers, body);
        configure(&mut request);
        let request = prepare_request(request).await?;
        let make_request = || request.clone();

        let response = run_with_request_telemetry(
            self.provider.retry.to_policy(),
            self.request_telemetry.clone(),
            make_request,
            |req| {
                let auth = self.auth.clone();
                let transport = &self.transport;
                async move {
                    let req = auth.apply_auth(req).await.map_err(TransportError::from)?;
                    codex_client::with_dispatch_guard(auth.dispatch_guard(), async {
                        match deadline {
                            Some(end) if Instant::now() >= end => Err(TransportError::Timeout),
                            Some(end) => transport.execute_with_deadline(req, end, None).await,
                            None => transport.execute(req).await,
                        }
                    })
                    .await
                }
            },
            deadline,
        )
        .await?;

        Ok(response)
    }
}
