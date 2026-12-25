//! Owns connecting with redirects and retries until a deadline.

use std::time::Duration;

pub(super) fn websocket_connect_retry_delay(error: &tungstenite::Error) -> Option<Duration> {
    match error {
        tungstenite::Error::Io(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::Interrupted
            ) =>
        {
            Some(Duration::from_millis(50))
        }
        tungstenite::Error::Http(response)
            if matches!(response.status().as_u16(), 429 | 502 | 503 | 504) =>
        {
            Some(
                response
                    .headers()
                    .get("Retry-After")
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| {
                        if let Ok(seconds) = value.parse::<u64>() {
                            return Some(Duration::from_secs(seconds));
                        }
                        let retry_at = httpdate::parse_http_date(value).ok()?;
                        Some(
                            retry_at
                                .duration_since(std::time::SystemTime::now())
                                .unwrap_or_default(),
                        )
                    })
                    .unwrap_or(Duration::from_millis(50)),
            )
        }
        _ => None,
    }
}
