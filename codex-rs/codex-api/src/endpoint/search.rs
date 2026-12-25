use crate::auth::SharedAuthProvider;
use crate::endpoint::session::SEARCH_REPLAY_STOPPED;
use crate::endpoint::session::EndpointSession;
use crate::endpoint::json_jobs::process_json_response;
use crate::endpoint::session::search_deadline_before_dispatch;
use crate::error::ApiError;
use crate::provider::Provider;
use crate::search::SearchRequest;
use crate::search::SearchResponse;
use codex_http_client::EncodedJsonBody;
use codex_http_client::HttpTransport;
use codex_http_client::RequestTelemetry;
use http::HeaderMap;
use http::Method;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;

pub struct SearchClient<T: HttpTransport> {
    session: EndpointSession<T>,
}

impl<T: HttpTransport> SearchClient<T> {
    pub const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(60);

    pub fn new(transport: T, provider: Provider, auth: SharedAuthProvider) -> Self {
        Self {
            session: EndpointSession::new(transport, provider, auth),
        }
    }

    pub fn with_telemetry(self, request: Option<Arc<dyn RequestTelemetry>>) -> Self {
        Self {
            session: self.session.with_request_telemetry(request),
        }
    }

    fn path() -> &'static str {
        "alpha/search"
    }

    pub async fn search(
        &self,
        request: &SearchRequest,
        extra_headers: HeaderMap,
    ) -> Result<SearchResponse, ApiError> {
        self.search_with_deadline(
            request,
            extra_headers,
            Instant::now() + Self::DEFAULT_OPERATION_TIMEOUT,
        )
        .await
    }

    /// Uses the caller's existing budget, including any setup before this call.
    pub async fn search_with_deadline(
        &self,
        request: &SearchRequest,
        extra_headers: HeaderMap,
        deadline: Instant,
    ) -> Result<SearchResponse, ApiError> {
        if Instant::now() >= deadline {
            return Err(search_deadline_before_dispatch());
        }
        let body = EncodedJsonBody::encode(request)
            .map_err(|e| ApiError::Stream(format!("failed to encode search request: {e}")))?;
        let resp = self
            .session
            // Includes encrypted output and JSON overhead, not a model token cap.
            .execute_non_idempotent_with_deadline(
                Method::POST,
                Self::path(),
                extra_headers,
                Some(body),
                32 * 1024 * 1024,
                Some(deadline),
            )
            .await?;
        let decoded = tokio::time::timeout_at(
            deadline,
            process_json_response(resp.body, move |body| {
                if Instant::now() >= deadline {
                    return Err(search_response_decode_deadline_exceeded());
                }
                serde_json::from_slice(&body).map_err(|error| {
                    ApiError::invalid_response(crate::responses_stream::decode_diagnostic(
                        "failed to decode search response",
                        &error,
                    ))
                })
            }),
        )
        .await;
        // timeout_at polls the inner future first; neither an inline decode nor
        // a worker result ready on that final poll may be accepted past expiry.
        if Instant::now() >= deadline {
            return Err(search_response_decode_deadline_exceeded());
        }
        decoded.map_err(|_| search_response_decode_deadline_exceeded())?
    }
}

fn search_response_decode_deadline_exceeded() -> ApiError {
    ApiError::ProviderFailure {
        code: Some(ApiError::SEARCH_DECODE_DEADLINE_CODE.into()),
        message: format!(
            "Search received a response, but decoding did not finish within the operation deadline. {SEARCH_REPLAY_STOPPED}"
        ),
    }
}

