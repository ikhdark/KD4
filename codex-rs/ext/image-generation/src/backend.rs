use std::sync::Arc;
use std::time::Duration;

use codex_api::ImageEditRequest;
use codex_api::ImageGenerationRequest;
use codex_api::ImageResponse;
use codex_api::ImagesClient;
use codex_api::ReqwestTransport;
use codex_api::TransportError;
use codex_http_client::RouteAwareClientPool;
use codex_model_provider::SharedModelProvider;
use http::HeaderMap;
use http::StatusCode;

struct ImageRequestTelemetry {
    span: tracing::Span,
}

impl ImageRequestTelemetry {
    fn record_attempt(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        transport_failed: bool,
        cancelled: bool,
        duration: Duration,
    ) {
        let http_failed = status.map(|status| !status.is_success());
        let attempt_duration_ms = duration.as_millis().min(u128::from(u64::MAX)) as u64;
        self.span.in_scope(|| {
            tracing::info!(
                event.name = "codex.image_api_request",
                attempt,
                status = status.map(|status| status.as_u16()),
                failed = transport_failed || cancelled || http_failed == Some(true),
                transport_failed,
                http_failed,
                cancelled,
                // This can include per-attempt auth and body collection, not just headers.
                attempt_duration_ms,
                // Compatibility alias for older log readers; not a header-only measurement.
                headers_duration_ms = attempt_duration_ms,
                "standalone image HTTP attempt settled"
            )
        });
    }
}

impl codex_api::RequestTelemetry for ImageRequestTelemetry {
    fn on_request(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    ) {
        let transport_failed =
            error.is_some_and(|error| !matches!(error, TransportError::Http { .. }));
        self.record_attempt(attempt, status, transport_failed, false, duration);
    }

    fn on_request_cancelled(&self, attempt: u64, duration: Duration) {
        self.record_attempt(attempt, None, false, true, duration);
    }
}

#[derive(Clone)]
pub(crate) struct CodexImagesBackend {
    provider: SharedModelProvider,
    http_clients: RouteAwareClientPool,
}

impl CodexImagesBackend {
    /// Creates a backend that sends image requests through the active model provider.
    pub(crate) fn new(provider: SharedModelProvider, http_clients: RouteAwareClientPool) -> Self {
        Self {
            provider,
            http_clients,
        }
    }

    /// Resolves the provider and auth required for the current image API request.
    async fn client(&self, path: &str) -> Result<ImagesClient<ReqwestTransport>, String> {
        let (provider, auth) = self
            .provider
            .resolve_unscoped_client_setup()
            .await
            .map_err(|err| err.to_string())?;
        let endpoint = provider.url_for_path(path);
        self.http_clients
            .client_for_url(&endpoint)
            .await
            .map_err(|err| err.to_string())?;
        Ok(ImagesClient::new(
            ReqwestTransport::from_client_pool(self.http_clients.clone()),
            provider,
            auth,
        )
        .with_telemetry(Some(Arc::new(ImageRequestTelemetry {
            span: tracing::Span::current(),
        }))))
    }

    /// Sends a standalone image generation request through the configured Images client.
    pub(crate) async fn generate(
        &self,
        request: ImageGenerationRequest,
    ) -> Result<ImageResponse, String> {
        self.client("images/generations")
            .await?
            .generate(&request, HeaderMap::new())
            .await
            .map_err(|err| err.to_string())
    }

    /// Sends a standalone image edit request through the configured Images client.
    pub(crate) async fn edit(&self, request: ImageEditRequest) -> Result<ImageResponse, String> {
        self.client("images/edits")
            .await?
            .edit(&request, HeaderMap::new())
            .await
            .map_err(|err| err.to_string())
    }
}
