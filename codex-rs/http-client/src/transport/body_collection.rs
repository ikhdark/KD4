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

/// Keep a single decoded chunk without copying, but always poll through EOF.
/// Drop the stream on overflow without draining or retrying.
pub(super) async fn collect_success_body(
    stream: impl futures::Stream<Item = Result<Bytes, reqwest::Error>>,
    limit: usize,
) -> Result<Bytes, TransportError> {
    tokio::pin!(stream);
    let mut remaining = limit;
    let mut first: Option<Bytes> = None;
    let mut body = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(ReqwestTransport::map_error)?;
        if chunk.len() > remaining {
            return Err(TransportError::ResponseTooLarge { limit });
        }
        if chunk.is_empty() {
            continue;
        }
        remaining -= chunk.len();
        if let Some(first) = first.take() {
            body.extend_from_slice(&first);
        } else if body.is_empty() {
            first = Some(chunk);
            continue;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(first.unwrap_or_else(|| Bytes::from(body)))
}
