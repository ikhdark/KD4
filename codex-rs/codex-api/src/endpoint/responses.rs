use crate::auth::SharedAuthProvider;
use crate::common::ResponseStream;
use crate::common::ResponsesApiRequest;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::requests::Compression;
use crate::requests::headers::build_session_headers;
use crate::requests::headers::insert_header;
use crate::requests::headers::subagent_header;
use crate::responses_stream::ScopedTokenReceiptLimit;
use crate::sse::spawn_response_stream_with_dialect;
use crate::telemetry::SseTelemetry;
use bytes::Bytes;
use codex_client::EncodedJsonBody;
use codex_client::HttpTransport;
use codex_client::RequestCompression;
use codex_client::RequestTelemetry;
use codex_protocol::protocol::SessionSource;
use http::HeaderMap;
use http::HeaderValue;
use http::Method;
use serde_json::Value;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;
use tracing::instrument;

pub struct ResponsesClient<T: HttpTransport> {
    session: EndpointSession<T>,
    sse_telemetry: Option<Arc<dyn SseTelemetry>>,
    ollama_single_summary: bool,
    stream_progress_timeout: Option<Duration>,
    http_response_header_timeout: Option<Duration>,
}

#[derive(Default)]
pub struct ResponsesOptions {
    pub session_id: Option<String>,
    pub thread_id: Option<String>,
    pub session_source: Option<SessionSource>,
    pub extra_headers: HeaderMap,
    pub compression: Compression,
    pub turn_state: Option<Arc<OnceLock<String>>>,
}

impl<T: HttpTransport> ResponsesClient<T> {
    pub fn new(transport: T, provider: Provider, auth: SharedAuthProvider) -> Self {
        Self {
            session: EndpointSession::new(transport, provider, auth),
            sse_telemetry: None,
            ollama_single_summary: false,
            stream_progress_timeout: None,
            http_response_header_timeout: None,
        }
    }

    pub fn with_telemetry(
        self,
        request: Option<Arc<dyn RequestTelemetry>>,
        sse: Option<Arc<dyn SseTelemetry>>,
    ) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
            sse_telemetry: sse,
            ollama_single_summary: self.ollama_single_summary,
            stream_progress_timeout: self.stream_progress_timeout,
            http_response_header_timeout: self.http_response_header_timeout,
        }
    }

    pub async fn stream_request(
        &self,
        request: ResponsesApiRequest,
        options: ResponsesOptions,
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_dispatch_ready(&request, options, |_| {})
            .await
    }

    /// Calls `dispatch_ready` after encoding but before transport dispatch.
    pub async fn stream_request_with_dispatch_ready(
        &self,
        request: &ResponsesApiRequest,
        options: ResponsesOptions,
        dispatch_ready: impl FnOnce(Bytes),
    ) -> Result<ResponseStream, ApiError> {
        self.stream_request_with_payload_observer(request, options, false, |bytes, _| {
            dispatch_ready(bytes);
        }).await
    }

    /// Calls `dispatch_ready` after JSON serialization and header construction,
    /// before request preparation, authentication, or transport I/O. This does
    /// not confirm dispatch.
    #[instrument(
        name = "responses.stream_request",
        level = "info",
        skip_all,
        fields(
            transport = "responses_http",
            http.method = "POST",
            api.path = "responses"
        )
    )]
    pub async fn stream_request_with_payload_observer(
        &self,
        request: &ResponsesApiRequest,
        options: ResponsesOptions,
        capture_digest: bool,
        dispatch_ready: impl FnOnce(Bytes, Option<String>),
    ) -> Result<ResponseStream, ApiError> {
        let ResponsesOptions {
            session_id,
            thread_id,
            session_source,
            extra_headers,
            compression,
            turn_state,
        } = options;

        let (body, digest) = if capture_digest {
            EncodedJsonBody::encode_with_sha256(request).map(|(body, digest)| (body, Some(digest)))
        } else {
            EncodedJsonBody::encode(request).map(|body| (body, None))
        }.map_err(|e| ApiError::Stream(format!("failed to encode responses request: {e}")))?;
        let encoded_request = body.shared_bytes();

        let mut headers = extra_headers;
        if let Some(ref thread_id) = thread_id {
            insert_header(&mut headers, "x-client-request-id", thread_id);
        }
        headers.extend(build_session_headers(session_id, thread_id));
        if let Some(subagent) = subagent_header(&session_source) {
            insert_header(&mut headers, "x-openai-subagent", &subagent);
        }

        let published_model = self
            .session
            .provider()
            .uses_published_openai_output_limits()
            .then_some(request.model.as_str());
        let scoped_receipt_limit = ScopedTokenReceiptLimit::for_request(published_model, None);
        dispatch_ready(encoded_request, digest);
        self.stream_encoded(body, headers, compression, turn_state, scoped_receipt_limit)
            .await
    }

    fn path() -> &'static str {
        "responses"
    }

    #[instrument(
        name = "responses.stream",
        level = "info",
        skip_all,
        fields(
            transport = "responses_http",
            http.method = "POST",
            api.path = "responses",
            turn.has_state = turn_state.is_some()
        )
    )]
    pub async fn stream(
        &self,
        body: Value,
        extra_headers: HeaderMap,
        compression: Compression,
        turn_state: Option<Arc<OnceLock<String>>>,
    ) -> Result<ResponseStream, ApiError> {
        let published_model = body
            .get("model")
            .and_then(Value::as_str)
            .filter(|_| self.session.provider().uses_published_openai_output_limits());
        let scoped_receipt_limit = ScopedTokenReceiptLimit::for_request(
            published_model,
            body.get("max_output_tokens").and_then(Value::as_u64),
        );
        let body = EncodedJsonBody::encode(&body)
            .map_err(|e| ApiError::Stream(format!("failed to encode responses request: {e}")))?;
        self.stream_encoded(
            body,
            extra_headers,
            compression,
            turn_state,
            scoped_receipt_limit,
        )
        .await
    }

    /// Enable only for the registered Ollama provider's single-summary dialect.
    pub fn with_ollama_summary_compat(mut self, enabled: bool) -> Self {
        self.ollama_single_summary = enabled;
        self
    }

    /// Override response progress silence after HTTP headers arrive.
    /// Does not change header acquisition or transport retries.
    pub fn with_stream_progress_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.stream_progress_timeout = timeout;
        self
    }

    /// Set the HTTP header allowance without changing response progress silence.
    pub fn with_http_response_header_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.http_response_header_timeout = timeout;
        self
    }

    async fn stream_encoded(
        &self,
        body: EncodedJsonBody,
        extra_headers: HeaderMap,
        compression: Compression,
        turn_state: Option<Arc<OnceLock<String>>>,
        scoped_receipt_limit: ScopedTokenReceiptLimit,
    ) -> Result<ResponseStream, ApiError> {
        let request_compression = match compression {
            Compression::None => RequestCompression::None,
            Compression::Zstd => RequestCompression::Zstd,
        };

        let stream_response = self
            .session
            .stream_encoded_json_with(
                Method::POST,
                Self::path(),
                extra_headers,
                Some(body),
                self.http_response_header_timeout,
                |req| {
                    req.headers.insert(
                        http::header::ACCEPT,
                        HeaderValue::from_static("text/event-stream"),
                    );
                    req.compression = request_compression;
                },
            )
            .await?;

        Ok(spawn_response_stream_with_dialect(
            stream_response.response,
            stream_response.timing,
            self.stream_progress_timeout
                .unwrap_or(self.session.provider().stream_idle_timeout),
            self.sse_telemetry.clone(),
            turn_state,
            self.ollama_single_summary,
            scoped_receipt_limit,
        ))
    }
}
