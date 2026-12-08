use codex_http_client::HttpError;
use codex_http_client::HttpResponse;

pub(crate) const DEVICE_AUTH_BODY_LIMIT: usize = 64 * 1024;
// Allow substantial headroom for multiple tokens and custom JWT claims.
pub(crate) const OAUTH_TOKEN_BODY_LIMIT: usize = 1024 * 1024;
pub(crate) const OAUTH_ERROR_BODY_LIMIT: usize = 8 * 1024;

#[derive(Debug, thiserror::Error)]
pub(crate) enum BoundedAuthBodyError {
    #[error(transparent)]
    Read(#[from] HttpError),
    #[error("{endpoint} response exceeds the {limit}-byte limit")]
    TooLarge { endpoint: &'static str, limit: usize },
}

/// Count actual body bytes after HTTP content decoding, not Content-Length.
/// Reuse the response parts so callers retain reqwest's charset handling and
/// error context when decoding the bounded, in-memory body.
pub(crate) async fn bounded_auth_response(
    mut response: HttpResponse,
    endpoint: &'static str,
    limit: usize,
) -> Result<HttpResponse, BoundedAuthBodyError> {
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| error.with_url(response.url().clone()))?
    {
        if chunk.len() > limit - body.len() {
            return Err(BoundedAuthBodyError::TooLarge { endpoint, limit });
        }
        body.extend_from_slice(&chunk);
        tokio::task::consume_budget().await;
    }
    let response: http::Response<_> = response.into();
    let (parts, _) = response.into_parts();
    Ok(HttpResponse::from(http::Response::from_parts(parts, body)))
}
