//! Connecting and moving payloads over stdio or WebSocket.

use std::collections::VecDeque;
use std::io::BufReader;
use std::path::Path;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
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
use crate::websocket::READ_DEADLINE_EXPIRED;

pub(crate) const HOLD_TOO_LONG: &str = "hold duration is too large";

const APP_SERVER_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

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

    pub(crate) fn service_lease_connection(&self, duration: Duration) -> Result<()> {
        let deadline = Instant::now()
            .checked_add(duration)
            .context(HOLD_TOO_LONG)?;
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
                    "{READ_DEADLINE_EXPIRED}"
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
