//! Owns connecting with redirects and retries until a deadline.

use std::time::Duration;
use anyhow::Context;
use std::time::Instant;
use url::Url;
use super::CONNECTION_DEADLINE_EXPIRED;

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

pub(super) async fn connect_until_deadline(
    deadline: Instant,
    url: String,
) -> std::prelude::v1::Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    anyhow::Error,
> {
    let mut last_error = None;
    let result = tokio::time::timeout_at(deadline.into(), async {
        loop {
            let mut target = url.clone();
            // Blocking tungstenite::connect followed up to three redirects.
            for redirect in 0..=3 {
                match tokio_tungstenite::connect_async_with_config(
                    target.as_str(),
                    None,
                    true,
                )
                .await
                {
                    Ok((socket, _response)) => return Ok(socket),
                    Err(tokio_tungstenite::tungstenite::Error::Http(response))
                        if response.status().is_redirection() && redirect < 3 =>
                    {
                        let location = response
                            .headers()
                            .get("Location")
                            .and_then(|location| location.to_str().ok())
                            .and_then(|location| {
                                let base = Url::parse(&target).ok()?;
                                let next = base.join(location).ok()?;
                                // As in tungstenite::connect, never follow a TLS
                                // redirect onto a plaintext connection.
                                if base.scheme() == "wss" && next.scheme() != "wss" {
                                    return None;
                                }
                                Some(next)
                            });
                        let Some(location) = location else {
                            return Err(tokio_tungstenite::tungstenite::Error::Http(
                                response,
                            ));
                        };
                        target = location.to_string();
                    }
                    Err(error) => {
                        let Some(delay) = websocket_connect_retry_delay(&error) else {
                            return Err(error);
                        };
                        last_error = Some(error);
                        tokio::time::sleep(delay).await;
                        break;
                    }
                }
            }
        }
    })
    .await;
    match result {
        Ok(result) => result.map_err(anyhow::Error::from),
        Err(error) => Err(last_error
            .map(anyhow::Error::from)
            .unwrap_or_else(|| error.into()))
        .context(CONNECTION_DEADLINE_EXPIRED),
    }
}
