use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::ArgAction;
use clap::Parser;
use clap::Subcommand;

mod client;
mod commands;
mod native_io;
mod process;
mod request_user_input;
mod websocket;

use commands::run_command;

// Preserve the original tracing target for command and client instrumentation.
const TRACE_TARGET: &str = module_path!();

const FINITE_CLEANUP_TIMEOUT: Duration = Duration::from_millis(250);
const PROMPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Minimal launcher that initializes the Codex app-server and logs the handshake.
#[derive(Parser)]
#[command(
    author = "Codex",
    version,
    about = "Bootstrap Codex app-server",
    long_about = "Bootstrap Codex app-server. Use --command-timeout-seconds 600 to bound setup, connection, and execution (including turn completion); transport and telemetry cleanup are separate. Terminal user-input requests are rejected in this mode. The test client never grants command or file-change approvals. On timeout, a remote turn may still be running: inspect its state rather than automatically resubmitting. Watch and login retain intentional unbounded waits. Set CODEX_APP_SERVER_TEST_CLIENT_WIRE_DUMP to enable full wire diagnostics (user input answers are redacted)."
)]
struct Cli {
    /// Path to the `codex` CLI binary. When set, requests use stdio by
    /// spawning `codex app-server` as a child process.
    #[arg(long, env = "CODEX_BIN", global = true)]
    codex_bin: Option<PathBuf>,

    /// Existing websocket server URL to connect to.
    ///
    /// If neither `--codex-bin` nor `--url` is provided, defaults to
    /// `ws://127.0.0.1:4222`.
    #[arg(long, env = "CODEX_APP_SERVER_URL", global = true)]
    url: Option<String>,

    /// Forwarded to the `codex` CLI as `--config key=value`. Repeatable.
    ///
    /// Example:
    ///   `--config 'model_reasoning_effort="high"'`
    #[arg(
        short = 'c',
        long = "config",
        value_name = "key=value",
        action = ArgAction::Append,
        global = true
    )]
    config_overrides: Vec<String>,

    /// JSON array of dynamic tool specs or a single tool object.
    /// Registration only: this client cannot execute dynamic tool calls.
    /// Prefix a filename with '@' to read from a file.
    ///
    /// Example:
    ///   --dynamic-tools '[{"type":"function","name":"demo","description":"Demo","inputSchema":{"type":"object"}}]'
    ///   --dynamic-tools @/path/to/tools.json
    #[arg(long, value_name = "json-or-@file", global = true)]
    dynamic_tools: Option<String>,

    /// Bound setup, connection, and execution (including turn completion).
    /// Transport and telemetry cleanup share an additional allowance of up to 250 ms.
    /// This noninteractive mode rejects
    /// terminal input; watch and login remain unbounded.
    #[arg(long, value_name = "seconds", value_parser = clap::value_parser!(u64).range(1..), global = true)]
    command_timeout_seconds: Option<u64>,

    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Start `codex app-server` on a websocket endpoint in the background (Windows only).
    ///
    /// Logs are written under the platform's temporary directory in
    /// `codex-app-server-test-client/`.
    Serve {
        /// WebSocket listen URL passed to `codex app-server --listen`.
        #[arg(long, default_value = "ws://127.0.0.1:4222")]
        listen: String,
        /// Kill any process listening on the same port before starting.
        #[arg(long, default_value_t = false)]
        kill: bool,
    },
    /// Send a user message through the Codex app-server.
    SendMessage {
        /// User message to send to Codex.
        user_message: String,
    },
    /// Send a user message through the app-server V2 thread/turn APIs.
    SendMessageV2 {
        /// Opt into experimental app-server methods and fields.
        #[arg(long)]
        experimental_api: bool,
        /// User message to send to Codex.
        user_message: String,
    },
    /// Resume a V2 thread by id, then send a user message.
    ResumeMessageV2 {
        /// Existing thread id to resume.
        thread_id: String,
        /// User message to send to Codex.
        user_message: String,
    },
    /// Resume a V2 thread and continuously stream notifications/events.
    ///
    /// This command only observes server requests without answering them.
    /// It does not auto-exit; stop it with Ctrl+C or terminate the process.
    ThreadResume {
        /// Existing thread id to resume.
        thread_id: String,
    },
    /// Initialize the app-server and dump all inbound messages until interrupted.
    ///
    /// This command only observes server requests without answering them.
    /// It does not auto-exit; stop it with Ctrl+C or terminate the process.
    Watch,
    /// Trigger the ChatGPT login flow and wait for completion.
    TestLogin {
        /// Use the device-code login flow instead of the browser callback flow.
        #[arg(long, default_value_t = false)]
        device_code: bool,
    },
    /// Fetch the current account rate limits from the Codex app-server.
    GetAccountRateLimits,
    /// List the available models from the Codex app-server.
    #[command(name = "model-list")]
    ModelList,
    /// List stored threads from the Codex app-server.
    #[command(name = "thread-list")]
    ThreadList {
        /// Number of threads to return.
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Acquire an out-of-band elicitation lease for a thread until this command disconnects.
    #[command(name = "thread-increment-elicitation")]
    ThreadIncrementElicitation {
        /// Existing thread id to update.
        thread_id: String,
    },
    /// Attempt an idempotent lease release from a new connection.
    #[command(name = "thread-decrement-elicitation")]
    ThreadDecrementElicitation {
        /// Existing thread id to update.
        thread_id: String,
        /// Lease token to probe; a different connection cannot release it.
        lease_id: String,
    },
    /// Hold one out-of-band elicitation lease on a single connection.
    #[command(name = "thread-hold-elicitation")]
    ThreadHoldElicitation {
        /// Existing thread id to pause.
        thread_id: String,
        /// Number of seconds to retain the lease before releasing it.
        #[arg(long)]
        hold_seconds: u64,
    },
}

pub async fn run() -> Result<()> {
    let cli = Cli::parse();
    let deadline = cli
        .command_timeout_seconds
        .map(|seconds| command_deadline(Duration::from_secs(seconds)))
        .transpose()?;
    validate_endpoint_options(&cli)?;
    let Some(deadline) = deadline else {
        return run_command(cli, None).await;
    };
    let budget = FiniteCommand {
        deadline,
        confirmed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    let observer = budget.clone();
    let (completed, result) = futures::channel::oneshot::channel();
    // Config and native process startup can enter blocking OS code. Keep the
    // finite command and its runtime teardown outside the observing runtime.
    let _worker = thread::Builder::new()
        .name("app-server-test-client-command".to_string())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("start finite command runtime")
                .and_then(|runtime| {
                    let result = runtime.block_on(run_command(cli, Some(budget)));
                    // An in-flight native setup lookup must not delay the report.
                    runtime.shutdown_timeout(Duration::ZERO);
                    result
                });
            let _ = completed.send(result);
        })
        .context("start finite command worker")?;
    match tokio::time::timeout_at(observer.cleanup_limit().into(), result).await {
        Ok(result) => result.context("finite command worker stopped")?,
        Err(_) if observer.is_confirmed() => {
            tracing::warn!("finite command succeeded; cleanup not confirmed by its deadline");
            Ok(())
        }
        Err(_) => bail!("finite command deadline and cleanup allowance expired; remote turn cancellation was not confirmed; do not automatically resubmit"),
    }
}

#[derive(Clone)]
struct FiniteCommand {
    deadline: Instant,
    confirmed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl FiniteCommand {
    fn cleanup_limit(&self) -> Instant {
        self.deadline.checked_add(FINITE_CLEANUP_TIMEOUT).unwrap_or(self.deadline)
    }

    fn confirm(&self) {
        self.confirmed.store(true, std::sync::atomic::Ordering::Release);
    }

    fn is_confirmed(&self) -> bool {
        self.confirmed.load(std::sync::atomic::Ordering::Acquire)
    }
}

enum Endpoint {
    SpawnCodex(PathBuf),
    ConnectWs(String),
    Budgeted(Box<Endpoint>, FiniteCommand),
}

impl Endpoint {
    fn deadline(&self) -> Option<Instant> {
        match self {
            Self::Budgeted(_, budget) => Some(budget.deadline),
            _ => None,
        }
    }
}


fn command_deadline(timeout: Duration) -> Result<Instant> {
    Instant::now().checked_add(timeout)
        .context("--command-timeout-seconds exceeds the representable deadline")
}

fn validate_endpoint_options(cli: &Cli) -> Result<()> {
    if cli.command_timeout_seconds.is_some()
        && !matches!(
            cli.command,
            CliCommand::SendMessage { .. }
                | CliCommand::SendMessageV2 { .. }
                | CliCommand::ResumeMessageV2 { .. }
                | CliCommand::GetAccountRateLimits
                | CliCommand::ModelList
                | CliCommand::ThreadList { .. }
        )
    {
        bail!("--command-timeout-seconds requires a finite noninteractive command");
    }

    if matches!(cli.command, CliCommand::Serve { .. }) {
        if cli.url.is_some() {
            bail!("serve does not support --url; use --listen to choose the binding");
        }
        return Ok(());
    }
    if matches!(
        cli.command,
        CliCommand::ThreadIncrementElicitation { .. }
            | CliCommand::ThreadDecrementElicitation { .. }
            | CliCommand::ThreadHoldElicitation { .. }
    ) {
        if !cli.config_overrides.is_empty() {
            bail!(
                "elicitation commands do not support --config; configure the existing websocket app-server instead"
            );
        }
        resolve_shared_websocket_url(
            cli.codex_bin.clone(),
            cli.url.clone(),
            "elicitation command",
        )?;
        return Ok(());
    }
    let endpoint = resolve_endpoint(cli.codex_bin.clone(), cli.url.clone())?;
    if matches!(endpoint, Endpoint::ConnectWs(_)) && !cli.config_overrides.is_empty() {
        bail!(
            "--config only configures a spawned app-server; use --codex-bin or configure the existing websocket server instead"
        );
    }
    Ok(())
}

fn resolve_endpoint(codex_bin: Option<PathBuf>, url: Option<String>) -> Result<Endpoint> {
    if codex_bin.is_some() && url.is_some() {
        bail!("--codex-bin and --url are mutually exclusive");
    }
    if let Some(codex_bin) = codex_bin {
        return Ok(Endpoint::SpawnCodex(codex_bin));
    }
    if let Some(url) = url {
        return Ok(Endpoint::ConnectWs(url));
    }
    Ok(Endpoint::ConnectWs("ws://127.0.0.1:4222".to_string()))
}

fn resolve_shared_websocket_url(
    codex_bin: Option<PathBuf>,
    url: Option<String>,
    command: &str,
) -> Result<String> {
    if codex_bin.is_some() {
        bail!(
            "{command} requires --url or an already-running websocket app-server; --codex-bin would spawn a private stdio app-server instead"
        );
    }

    Ok(url.unwrap_or_else(|| "ws://127.0.0.1:4222".to_string()))
}

async fn until<T>(
    deadline: Option<Instant>,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline.into(), operation)
            .await
            .context("operation deadline expired")?,
        None => operation.await,
    }
}
