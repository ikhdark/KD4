use crate::auth::SharedAuthProvider;
use crate::endpoint::session::EndpointSession;
use crate::endpoint::json_jobs::process_json_response;
use crate::error::ApiError;
use crate::images::ImageEditRequest;
use crate::images::ImageGenerationRequest;
use crate::images::ImageResponse;
use crate::provider::Provider;
use codex_http_client::EncodedJsonBody;
use codex_http_client::HttpTransport;
use codex_http_client::RequestTelemetry;
use http::HeaderMap;
use serde::Serialize;
use std::sync::Arc;

pub struct ImagesClient<T: HttpTransport> {
    session: EndpointSession<T>,
}

impl<T: HttpTransport> ImagesClient<T> {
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

    pub async fn generate(
        &self,
        request: &ImageGenerationRequest,
        extra_headers: HeaderMap,
    ) -> Result<ImageResponse, ApiError> {
        self.post_image_request(
            "images/generations",
            request,
            extra_headers,
            "image generation",
        )
        .await
    }

    pub async fn edit(
        &self,
        request: &ImageEditRequest,
        extra_headers: HeaderMap,
    ) -> Result<ImageResponse, ApiError> {
        self.post_image_request(
            "images/edits",
            request,
            extra_headers,
            "image edit",
        )
        .await
    }

    async fn post_image_request<R: Serialize>(
        &self,
        path: &str,
        request: &R,
        extra_headers: HeaderMap,
        operation: &'static str,
    ) -> Result<ImageResponse, ApiError> {
        // The one image may contain 64 MiB of decoded data. Allow base64 plus
        // worst-case JSON Unicode escapes and one MiB of envelope metadata.
        let max_response_bytes = (64_usize * 1024 * 1024).div_ceil(3) * 4 * 6 + 1024 * 1024;
        let body = EncodedJsonBody::encode(request)
            .map_err(|e| ApiError::Stream(format!("failed to encode {operation} request: {e}")))?;
        let resp = self
            .session
            .execute_non_idempotent_with_deadline(
                path,
                extra_headers,
                body,
                max_response_bytes,
                None,
            )
            .await?;
        process_json_response(resp.body, move |body| {
            serde_json::from_slice(&body).map_err(|error| {
                ApiError::invalid_response(crate::responses_stream::decode_diagnostic(
                    &format!("failed to decode {operation} response"),
                    &error,
                ))
            })
        })
        .await
    }
}

