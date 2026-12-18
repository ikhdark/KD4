use std::collections::VecDeque;
use std::io::BufReader;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use super::CodexClient;
use super::RPC_TIMEOUT;
use crate::Endpoint;
use crate::FiniteCommand;
use crate::native_io::CommandOutput;
use crate::native_io::StdioLineReader;
use crate::native_io::WriteWorker;
use crate::process::add_codex_parent_to_path;
use crate::websocket::BlockingWebSocket;

const APP_SERVER_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const APP_SERVER_FORCED_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
const APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(super) enum ClientTransport {
    Stdio {
        child: std::sync::Arc<std::sync::Mutex<Child>>,
        stdin: Option<WriteWorker>,
        stdout: StdioLineReader,
    },
    WebSocket {
        url: String,
        socket: Box<BlockingWebSocket>,
    },
}

impl CodexClient {
    pub(crate) fn connect(endpoint: &Endpoint, config_overrides: &[String]) -> Result<Self> {
        let (endpoint, budget) = match endpoint {
            Endpoint::Budgeted(endpoint, budget) => (endpoint.as_ref(), Some(budget)),
            endpoint => (endpoint, None),
        };
        let deadline = budget.map(|budget| budget.deadline);
        if let Some(deadline) = deadline {
            anyhow::ensure!(Instant::now() < deadline, "finite command deadline expired before connection");
        }
        let mut client = match endpoint {
            Endpoint::SpawnCodex(codex_bin) => {
                Self::spawn_stdio(codex_bin, config_overrides, deadline)
            }
            Endpoint::ConnectWs(url) => Self::connect_websocket(url, deadline),
            Endpoint::Budgeted(..) => unreachable!("budget is attached at endpoint resolution"),
        }?;
        client.noninteractive = deadline.is_some();
        client.shutdown_deadline = budget.map(FiniteCommand::cleanup_limit);
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            client.shutdown_grace = Duration::ZERO;
            bail!("finite command deadline expired during connection");
        }
        Ok(client)
    }

    fn spawn_stdio(
        codex_bin: &Path,
        config_overrides: &[String],
        deadline: Option<Instant>,
    ) -> Result<Self> {
        let codex_bin_display = codex_bin.display();
        let mut cmd = Command::new(codex_bin);
        add_codex_parent_to_path(&mut cmd, codex_bin)?;
        for override_kv in config_overrides {
            cmd.arg("--config").arg(override_kv);
        }
        anyhow::ensure!(
            deadline.is_none_or(|deadline| Instant::now() < deadline),
            "finite command deadline expired before starting app-server"
        );
        let mut codex_app_server = cmd
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to start `{codex_bin_display}` app-server"))?;

        let stdin = codex_app_server
            .stdin
            .take()
            .context("codex app-server stdin unavailable")?;
        let stdout = codex_app_server
            .stdout
            .take()
            .context("codex app-server stdout unavailable")?;

        Ok(Self::from_transport(ClientTransport::Stdio {
            child: std::sync::Arc::new(std::sync::Mutex::new(codex_app_server)),
            stdin: Some(WriteWorker::new(stdin, 1)),
            stdout: BufReader::new(stdout).into(),
        }))
    }

    fn connect_websocket(url: &str, deadline: Option<Instant>) -> Result<Self> {
        let parsed = Url::parse(url).with_context(|| format!("invalid websocket URL `{url}`"))?;
        let socket = BlockingWebSocket::connect(parsed.as_str(), deadline).with_context(|| {
            format!(
                "failed to connect to websocket app-server at `{url}`; if no server is running, start one with `codex-app-server-test-client serve --listen {url}`"
            )
        })?;
        Ok(Self::from_transport(ClientTransport::WebSocket {
            url: url.to_string(),
            socket: Box::new(socket),
        }))
    }

    fn from_transport(transport: ClientTransport) -> Self {
        Self {
            transport,
            shutdown_grace: APP_SERVER_GRACEFUL_SHUTDOWN_TIMEOUT,
            shutdown_deadline: None,
            operation_deadline: None,
            noninteractive: false,
            observe_only: false,
            output: CommandOutput::default(),
            pending_prompts: VecDeque::new(),
            pending_prompt_wire_bytes: 0,
            active_prompt: None,
            wire_dump: std::env::var_os("CODEX_APP_SERVER_TEST_CLIENT_WIRE_DUMP").is_some(),
            pending_notifications: VecDeque::new(),
            pending_notification_wire_bytes: 0,
            command_approval_count: 0,
        }
    }

    /// Bounds a finite client operation, including its synchronous child RPC/turn IO.
    /// Expiry terminates this owned stdio server; callers must not treat its remote state as known.
    pub(crate) fn with_operation_deadline<T>(
        &mut self,
        deadline: Instant,
        operation: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let deadline = self
            .operation_deadline
            .map_or(deadline, |prior| prior.min(deadline));
        deadline
            .checked_duration_since(Instant::now())
            .context("smoke operation deadline expired before starting IO")?;
        // Reuse an enclosing watchdog when it already enforces this budget.
        if self
            .operation_deadline
            .is_some_and(|prior| prior <= deadline)
        {
            return operation(self);
        }
        let scoped_output = self.output.with_deadline(Some(deadline));
        let previous_output = std::mem::replace(&mut self.output, scoped_output);
        let result = self.with_new_operation_deadline(deadline, |client| {
            let result = operation(client);
            let displayed = client.output.finish();
            result.and_then(|value| displayed.map(|()| value))
        });
        self.output = previous_output;
        result
    }

    fn with_new_operation_deadline<T>(
        &mut self,
        deadline: Instant,
        operation: impl FnOnce(&mut Self) -> Result<T>,
    ) -> Result<T> {
        let ClientTransport::Stdio { child, .. } = &self.transport else {
            let previous = self.operation_deadline.replace(deadline);
            let result = operation(self);
            self.operation_deadline = previous;
            anyhow::ensure!(Instant::now() < deadline, "smoke operation deadline expired");
            return result;
        };
        let child = std::sync::Arc::clone(child);
        let cleanup_limit = self.shutdown_deadline;
        let previous = self.operation_deadline.replace(deadline);
        let result = thread::scope(|scope| {
            let (stop_tx, stop_rx) = std::sync::mpsc::channel::<bool>();
            let watchdog = scope.spawn(move || -> Result<()> {
                if matches!(
                    stop_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())),
                    Ok(true) | Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                ) {
                    let mut child = child
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let force_limit = Instant::now() + APP_SERVER_FORCED_SHUTDOWN_TIMEOUT;
                    let force_limit = cleanup_limit.map_or(force_limit, |limit| limit.min(force_limit));
                    stop_owned_stdio_child(&mut child, force_limit)
                        .context("stop timed-out smoke app-server")?;
                }
                Ok(())
            });
            let result = operation(self);
            let expired = Instant::now() >= deadline;
            let _ = stop_tx.send(expired);
            let cleanup = watchdog
                .join()
                .map_err(|_| anyhow::anyhow!("smoke deadline watchdog panicked"))
                .and_then(|result| result);
            if let Err(error) = cleanup {
                tracing::warn!(target: crate::TRACE_TARGET, %error, "operation watchdog cleanup incomplete");
            }
            if expired {
                bail!("smoke operation deadline expired; app-server state may be unknown");
            }
            result
        });
        self.operation_deadline = previous;
        if Instant::now() >= deadline {
            self.shutdown_grace = Duration::ZERO;
        }
        result
    }

    pub(super) fn check_operation_deadline(&self) -> Result<()> {
        if self
            .operation_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            bail!("smoke operation deadline expired before further IO");
        }
        Ok(())
    }

    pub(crate) fn service_lease_connection(&self, duration: Duration) -> Result<()> {
        let deadline = Instant::now()
            .checked_add(duration)
            .context("hold duration is too large")?;
        let ClientTransport::WebSocket { socket, url } = &self.transport else {
            bail!("holding an elicitation lease requires a websocket connection");
        };

        while Instant::now() < deadline {
            // No application consumer is active during the hold. Drain in
            // wire order without retaining messages or answering server requests.
            if let Some(Message::Close(_)) = socket.read(Some(deadline), true)? {
                bail!("websocket app-server at `{url}` closed the connection during the lease hold");
            }
        }
        Ok(())
    }

    pub(super) fn write_payload(&mut self, payload: &str) -> Result<()> {
        self.check_operation_deadline()?;
        match &mut self.transport {
            ClientTransport::Stdio { stdin, .. } => {
                let writer = stdin.as_ref().context("codex app-server stdin closed")?;
                let deadline = self.operation_deadline.unwrap_or_else(|| Instant::now() + RPC_TIMEOUT);
                let mut bytes = Vec::with_capacity(payload.len() + 1);
                bytes.extend_from_slice(payload.as_bytes());
                bytes.push(b'\n');
                if let Err(error) = writer.write(bytes, deadline) {
                    // The previous write may still be completing. Never queue
                    // another frame on this connection after an uncertain write.
                    *stdin = None;
                    return Err(error).context("write payload to codex app-server");
                }
                Ok(())
            }
            ClientTransport::WebSocket { socket, url } => {
                socket
                    .send(
                        Message::Text(payload.to_string().into()),
                        Some(
                            self.operation_deadline
                                .unwrap_or_else(|| Instant::now() + RPC_TIMEOUT),
                        ),
                    )
                    .with_context(|| format!("failed to write websocket message to `{url}`"))?;
                Ok(())
            }
        }
    }

    pub(super) fn read_payload(&mut self, poll: bool) -> Result<Option<String>> {
        self.check_operation_deadline()?;
        let deadline = self.operation_deadline;
        match &mut self.transport {
            ClientTransport::Stdio { stdout, .. } => stdout.read(deadline, poll),
            ClientTransport::WebSocket { socket, url } => loop {
                // A continuously ready stream of non-text frames cannot bypass
                // the RPC deadline even if the async timeout polls IO first.
                anyhow::ensure!(
                    deadline.is_none_or(|deadline| Instant::now() < deadline),
                    "websocket read deadline expired"
                );
                let Some(frame) = socket
                    .read(deadline, poll)
                    .with_context(|| format!("failed to read websocket message from `{url}`"))?
                else {
                    return Ok(None);
                };
                match frame {
                    Message::Text(text) => return Ok(Some(text.to_string())),
                    Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {
                        if poll {
                            return Ok(None);
                        }
                    }
                    Message::Close(_) => {
                        bail!("websocket app-server at `{url}` closed the connection")
                    }
                }
            },
        }
    }
}

impl Drop for CodexClient {
    fn drop(&mut self) {
        let ClientTransport::Stdio { child, stdin, .. } = &mut self.transport else {
            return;
        };

        let _ = stdin.take();
        let mut child = child
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        // Give a normal child EOF first. A finite command reserves time for
        // forced termination within the same absolute cleanup allowance.
        let now = Instant::now();
        let grace = if self.shutdown_deadline.is_some() {
            self.shutdown_grace.min(APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL)
        } else {
            self.shutdown_grace
        };
        let cleanup_limit = self.shutdown_deadline.unwrap_or(
            now + grace + APP_SERVER_FORCED_SHUTDOWN_TIMEOUT,
        );
        let grace_limit = (now + grace).min(cleanup_limit);
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let output = self.output.with_deadline(Some(cleanup_limit));
                let _ = output.write(format_args!("[codex app-server exited: {status}]\n"));
                let _ = output.finish();
                return;
            }

            let remaining = grace_limit.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            thread::sleep(APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL.min(remaining));
        }

        if let Err(error) = stop_owned_stdio_child(&mut child, cleanup_limit) {
            tracing::warn!(target: crate::TRACE_TARGET, %error, "owned app-server cleanup not confirmed");
        }
    }
}

fn stop_owned_stdio_child(child: &mut Child, deadline: Instant) -> Result<()> {
    if child.try_wait()?.is_some() {
        return Ok(());
    }
    if let Err(error) = child.kill()
        && child.try_wait()?.is_none()
    {
        return Err(error).context("terminate owned app-server child");
    }
    loop {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "timed out reaping owned app-server child");
        thread::sleep(APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL.min(remaining));
    }
}
