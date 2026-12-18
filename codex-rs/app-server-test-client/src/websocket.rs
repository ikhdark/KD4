use super::PROMPT_POLL_INTERVAL;
use super::until;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use futures::SinkExt;
use futures::StreamExt;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

enum WebSocketOperation {
    Read(Option<Instant>, bool, mpsc::Sender<Result<Option<Message>>>),
    Send(Message, Option<Instant>, mpsc::Sender<Result<()>>),
}

/// Own the async socket and runtime together so connection cancellation closes
/// the socket, including during proxy, TLS, and HTTP handshakes. The rest of the
/// interactive client keeps its synchronous request/response interface.
pub(super) struct BlockingWebSocket {
    operations: Option<mpsc::Sender<WebSocketOperation>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl BlockingWebSocket {
    pub(super) fn connect(url: &str, deadline: Option<Instant>) -> Result<Self> {
        let local_deadline = Instant::now() + Duration::from_secs(10);
        let deadline = deadline.map_or(local_deadline, |limit| limit.min(local_deadline));
        Self::connect_with_runtime(url, deadline, || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
        })
    }

    fn connect_with_runtime(
        url: &str,
        deadline: Instant,
        build_runtime: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime> + Send + 'static,
    ) -> Result<Self> {
        let (operations_tx, operations_rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let url = url.to_string();
        let worker = thread::spawn(move || {
            let runtime = match build_runtime() {
                Ok(runtime) => runtime,
                Err(error) => {
                    // If the receiver has gone away, there is no caller left to report to.
                    let _ = ready_tx.send(Err(anyhow::Error::from(error)));
                    return;
                }
            };
            let connection = runtime.block_on(async {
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
                    .context("websocket connection deadline expired"),
                }
            });
            let mut socket = match connection {
                Ok(socket) => socket,
                Err(error) => {
                    // A timed-out connect has dropped its owned socket futures.
                    // An already-running OS DNS lookup cannot be cancelled; do
                    // not make runtime teardown extend the caller's deadline.
                    runtime.shutdown_timeout(Duration::ZERO);
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            };
            if ready_tx.send(Ok(())).is_err() {
                return;
            }
            while let Ok(operation) = operations_rx.recv() {
                match operation {
                    WebSocketOperation::Read(deadline, poll, response) => {
                        let result = runtime.block_on(async {
                            let now = Instant::now();
                            if deadline.is_some_and(|deadline| now >= deadline) {
                                if poll {
                                    return Ok(None);
                                }
                                bail!("websocket read deadline expired");
                            }
                            let next = async {
                                let message = socket.next().await.context("websocket stream ended")??;
                                if matches!(message, Message::Ping(_)) {
                                    // Tungstenite queues the Pong on read. Flush it
                                    // even if the peer sends no further frames.
                                    socket.flush().await?;
                                }
                                Ok(Some(message))
                            };
                            if poll {
                                // An idle poll is not a transport failure. Also
                                // cap it by the caller's remaining operation budget.
                                let poll_deadline = now + PROMPT_POLL_INTERVAL;
                                let poll_deadline = deadline.map_or(poll_deadline, |limit| limit.min(poll_deadline));
                                return match tokio::time::timeout_at(poll_deadline.into(), next).await {
                                    Ok(result) => result,
                                    Err(_) => Ok(None),
                                };
                            }
                            let result = until(deadline, next).await?;
                            anyhow::ensure!(
                                deadline.is_none_or(|deadline| Instant::now() < deadline),
                                "websocket read deadline expired"
                            );
                            Ok(result)
                        });
                        let failed = result.is_err();
                        if response.send(result).is_err() || failed {
                            break;
                        }
                    }
                    WebSocketOperation::Send(message, deadline, response) => {
                        let result = runtime.block_on(async {
                            anyhow::ensure!(
                                deadline.is_none_or(|deadline| Instant::now() < deadline),
                                "websocket write deadline expired before IO"
                            );
                            until(deadline, async {
                                socket.send(message).await.map_err(anyhow::Error::from)
                            }).await
                        });
                        let failed = result.is_err();
                        if response.send(result).is_err() || failed {
                            break;
                        }
                    }
                }
            }
        });
        let ready = ready_rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        if matches!(ready, Err(mpsc::RecvTimeoutError::Timeout)) {
            // Don't join an unfinished connection worker; it owns the same deadline.
            bail!("websocket connection deadline expired");
        }
        ready.context("websocket connection worker stopped")??;
        anyhow::ensure!(
            Instant::now() < deadline,
            "websocket connection deadline expired"
        );
        let client = Self {
            operations: Some(operations_tx),
            worker: Some(worker),
        };
        Ok(client)
    }

    pub(super) fn read(&self, deadline: Option<Instant>, poll: bool) -> Result<Option<Message>> {
        let (response, receiver) = mpsc::channel();
        self.operations
            .as_ref()
            .context("websocket worker closed")?
            .send(WebSocketOperation::Read(deadline, poll, response))
            .context("websocket worker stopped")?;
        receiver.recv().context("websocket read worker stopped")?
    }

    pub(super) fn send(&self, message: Message, deadline: Option<Instant>) -> Result<()> {
        let (response, receiver) = mpsc::channel();
        self.operations
            .as_ref()
            .context("websocket worker closed")?
            .send(WebSocketOperation::Send(message, deadline, response))
            .context("websocket worker stopped")?;
        receiver.recv().context("websocket write worker stopped")?
    }
}

fn websocket_connect_retry_delay(error: &tungstenite::Error) -> Option<Duration> {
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

impl Drop for BlockingWebSocket {
    fn drop(&mut self) {
        drop(self.operations.take());
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            eprintln!("websocket client worker panicked");
        }
    }
}
