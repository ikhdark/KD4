//! Owns bounded reading of remote-control backend responses without exposing their content.

use std::io::ErrorKind;
use std::io;

use axum::http::HeaderMap;
use axum::http::StatusCode;

const REMOTE_CONTROL_RESPONSE_BODY_MAX_BYTES: usize = 4096;

pub(super) const REMOTE_CONTROL_RESPONSE_READ_MAX_BYTES: usize = 1024 * 1024;

const REMOTE_CONTROL_FAILURE_BODY_TIMEOUT: std::time::Duration =
    std::time::Duration::from_millis(100);

const REQUEST_ID_HEADER: &str = "x-request-id";

const OAI_REQUEST_ID_HEADER: &str = "x-oai-request-id";

const CF_RAY_HEADER: &str = "cf-ray";

// Enrollment and pairing consume the full bounded body to distinguish a
// deleted server from a generic 404. These requests have a total HTTP timeout,
// including the body; a read error must leave the original 404 unclassified.
pub(in crate::transport::remote_control) async fn read_remote_control_enrollment_response_body(
    response: codex_http_client::HttpResponse,
) -> io::Result<Vec<u8>> {
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(read_remote_control_response_body(response).await.unwrap_or_default());
    }
    read_remote_control_response_body_for_status(response).await
}

// For other statuses, body reads are best-effort diagnostics, not recovery input.
pub(in crate::transport::remote_control) async fn read_remote_control_response_body_for_status(
    mut response: codex_http_client::HttpResponse,
) -> io::Result<Vec<u8>> {
    if response.status().is_success() {
        return read_remote_control_response_body(response).await;
    }
    let diagnostics = async {
        let mut body = Vec::new();
        // Only report the size of a complete diagnostic body.
        while let Some(chunk) = response.chunk().await.ok()? {
            if chunk.len() > REMOTE_CONTROL_RESPONSE_BODY_MAX_BYTES - body.len() {
                return None;
            }
            body.extend_from_slice(&chunk);
        }
        Some(body)
    };
    Ok(tokio::time::timeout(REMOTE_CONTROL_FAILURE_BODY_TIMEOUT, diagnostics)
        .await
        .ok()
        .flatten()
        .unwrap_or_default())
}

pub(in crate::transport::remote_control) async fn read_remote_control_response_body(
    mut response: codex_http_client::HttpResponse,
) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|err| {
        io::Error::new(
            if err.is_timeout() {
                ErrorKind::TimedOut
            } else {
                ErrorKind::Other
            },
            err.without_url(),
        )
    })? {
        if chunk.len() > REMOTE_CONTROL_RESPONSE_READ_MAX_BYTES - body.len() {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "remote control response exceeds 1 MiB limit",
            ));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

pub(in crate::transport::remote_control) fn format_remote_control_decode_error(err: &serde_json::Error) -> String {
    // Serde's display text can echo a credential supplied as an unexpected value.
    format!(
        "{:?} at line {} column {}",
        err.classify(),
        err.line(),
        err.column()
    )
}

pub(in crate::transport::remote_control) fn describe_remote_control_error_body(body: &[u8]) -> String {
    // Error bodies can echo the original credential-bearing URL, including
    // inside free-form JSON messages. Log size, not server-controlled content.
    format!("{} bytes (content omitted)", body.len())
}

pub(crate) fn format_headers(headers: &HeaderMap) -> String {
    let request_id_str = headers
        .get(REQUEST_ID_HEADER)
        .or_else(|| headers.get(OAI_REQUEST_ID_HEADER))
        .map(|value| value.to_str().unwrap_or("<invalid utf-8>").to_owned())
        .unwrap_or_else(|| "<none>".to_owned());
    let cf_ray_str = headers
        .get(CF_RAY_HEADER)
        .map(|value| value.to_str().unwrap_or("<invalid utf-8>").to_owned())
        .unwrap_or_else(|| "<none>".to_owned());
    format!("request-id: {request_id_str}, cf-ray: {cf_ray_str}")
}
