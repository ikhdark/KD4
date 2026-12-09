use crate::auth::SharedAuthProvider;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::telemetry::TimedStreamResponse;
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
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::instrument;

// Keep ordinary metadata responses inline. Large JSON jobs share one bound so
// endpoint concurrency cannot turn spawn_blocking into an unbounded CPU queue.
const INLINE_JSON_RESPONSE_BYTES: usize = 64 * 1024;
static ENDPOINT_JSON_JOBS: Semaphore = Semaphore::const_new(2);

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
    let permit = ENDPOINT_JSON_JOBS
        .acquire()
        .await
        .expect("endpoint JSON semaphore is never closed");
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

/// Opt-in, one-shot KDR observation at the real pre-dispatch auth boundary.
/// An operator must arm an exact private loopback URL after the seed turn.
async fn kdr_transient_auth_probe(request_url: &str, attempt: u64) -> bool {
    let Some(path) = std::env::var_os("CODEX_KDR_TRANSIENT_AUTH_ARM") else {
        return false;
    };
    let Ok(url) = url::Url::parse(request_url) else {
        return false;
    };
    if url.scheme() != "http" || url.host_str() != Some("127.0.0.1") {
        return false;
    }

    let request_url = request_url.to_owned();
    // Keep the arm check and one-shot marker write in the same blocking job.
    let observation = tokio::task::spawn_blocking(move || {
        let path = std::path::PathBuf::from(path);
        if std::fs::read_to_string(&path).ok().as_deref() != Some(request_url.as_str()) {
            return false;
        }
        let Ok(mut marker) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path.with_extension("used"))
        else {
            return false;
        };
        let observation = serde_json::json!({
            "phase": "transient_auth_before_dispatch",
            "attempt": attempt,
        })
        .to_string();
        std::io::Write::write_all(&mut marker, observation.as_bytes()).is_ok()
    })
    .await;
    matches!(observation, Ok(true))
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

    pub(crate) fn provider(&self) -> &Provider {
        &self.provider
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
                            if deadline.is_some() {
                                transport
                                    .execute_with_dispatch_observation(req, Arc::clone(&may_have_dispatched))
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
            Err(error @ TransportError::Connection(_))
                if deadline.is_some() && may_have_dispatched.load(Ordering::Relaxed) =>
            {
                Err(unknown_dispatch_outcome(error, true))
            }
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
                    codex_client::with_dispatch_guard(auth.dispatch_guard(), transport.execute(req))
                        .await
                }
            },
        )
        .await?;

        Ok(response)
    }

    #[instrument(
        name = "endpoint_session.stream_encoded_json_with",
        level = "info",
        skip_all,
        fields(http.method = %method, api.path = path)
    )]
    pub(crate) async fn stream_encoded_json_with<C>(
        &self,
        method: Method,
        path: &str,
        extra_headers: HeaderMap,
        body: Option<EncodedJsonBody>,
        http_response_header_timeout: Option<Duration>,
        configure: C,
    ) -> Result<TimedStreamResponse, ApiError>
    where
        C: Fn(&mut Request),
    {
        let body = body.map(RequestBody::EncodedJson);
        let mut request = self.make_request(&method, path, &extra_headers, body);
        configure(&mut request);
        let request = prepare_request(request).await?;
        let make_request = || request.clone();
        let header_timeout =
            http_response_header_timeout.unwrap_or(self.provider.stream_idle_timeout);
        let header_deadline_elapsed = AtomicBool::new(false);

        // The new header deadline must not replay an ambiguously dispatched
        // model request. Native post-send errors need the same outer guard.
        // Scope the deadline to obtaining headers, not the response body's lifetime.
        let stream = run_with_request_telemetry_non_idempotent(
            self.provider.retry.to_policy(),
            self.request_telemetry.clone(),
            make_request,
            |req, attempt| {
                let auth = self.auth.clone();
                let transport = &self.transport;
                let header_deadline_elapsed = &header_deadline_elapsed;
                let request_telemetry = self.request_telemetry.clone();
                async move {
                    let req = if kdr_transient_auth_probe(&req.url, attempt).await {
                        Err(crate::auth::AuthError::Transient(
                            "KDR one-shot private auth observation".into(),
                        ))
                    } else {
                        auth.apply_auth(req).await
                    }
                    .map_err(TransportError::from)?;
                    if let Some(telemetry) = request_telemetry {
                        telemetry.on_request_dispatched_attempt(attempt);
                    }
                    // Authentication and safe pre-dispatch retry backoff are
                    // not response silence. Give each dispatch its own budget.
                    // This marker stays set across redirect and route fallback hops.
                    let may_have_dispatched = Arc::new(AtomicBool::new(false));
                    let result = codex_client::with_dispatch_guard(
                        auth.dispatch_guard(),
                        transport.stream_with_header_timeout_and_dispatch_observation(
                            req,
                            header_timeout,
                            Arc::clone(&may_have_dispatched),
                        ),
                    )
                    .await;
                    match result {
                        Ok(Err(TransportError::Timeout)) | Err(_)
                            if !may_have_dispatched.load(Ordering::Relaxed) =>
                        {
                            Err(TransportError::ConnectionTimeout)
                        }
                        Ok(result) => result,
                        Err(_) => {
                            header_deadline_elapsed.store(true, Ordering::Relaxed);
                            Err(TransportError::Timeout)
                        }
                    }
                    .map(|response| TimedStreamResponse {
                        response,
                        timing: codex_http_client::TransportTimingHandoff::capture(),
                    })
                }
            },
        )
        .await;
        if header_deadline_elapsed.load(Ordering::Relaxed) {
            return Err(ApiError::ProviderFailure {
                code: Some("response_header_timeout".to_string()),
                message: format!(
                    "deadline waiting for model response headers after {}ms",
                    header_timeout.as_millis()
                ),
            });
        }

        match stream {
            Err(error)
                if matches!(&error, TransportError::Timeout | TransportError::Network(_))
                    || matches!(&error, TransportError::Connection(error) if !error.initial_request_not_sent()) =>
            {
                Err(ApiError::ProviderFailure {
                    code: Some("dispatch_outcome_unknown".to_string()),
                    message: format!(
                        "Model request outcome is unknown after dispatch ({error}); automatic replay was stopped to avoid duplicate generation."
                    ),
                })
            }
            result => Ok(result?),
        }
    }
}
