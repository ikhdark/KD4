//! Owns how much of a response body is read, within which time.

use bytes::Bytes;
use futures::StreamExt;
use tokio::time::Instant as TokioInstant;

use crate::error::TransportError;
use super::ReqwestTransport;

/// How long reading the body of a failed response may take.
pub const ERROR_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const DIAGNOSTIC_DEADLINE_REACHED: &str = "diagnostic deadline reached";

/// Collect a bounded diagnostic prefix under one deadline. Failure headers
/// remain authoritative when body delivery stalls or exceeds the byte limit.
pub async fn collect_error_body(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
) -> Option<String> {
    collect_error_body_before(stream, None).await
}

pub(super) async fn collect_error_body_before(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
    request_deadline: Option<TokioInstant>,
) -> Option<String> {
    tokio::pin!(stream);
    let cap = TokioInstant::now() + ERROR_BODY_TIMEOUT;
    let deadline = request_deadline.map_or(cap, |deadline| cap.min(deadline));
    let mut body = Vec::new();
    let reason = loop {
        if tokio::time::Instant::now() >= deadline {
            break DIAGNOSTIC_DEADLINE_REACHED;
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
            Err(_) => break DIAGNOSTIC_DEADLINE_REACHED,
        }
    };
    Some(format!(
        "{}\n[HTTP error body incomplete: {reason}]",
        String::from_utf8_lossy(&body)
    ))
}

pub(super) async fn collect_success_body(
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
