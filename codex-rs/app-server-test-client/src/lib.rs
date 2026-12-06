use std::collections::HashMap;
use std::collections::VecDeque;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::fs::OpenOptions;
use std::io::BufRead;
use std::io::BufReader;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::ChildStdout;
use std::process::Command;
use std::process::Stdio;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::ArgAction;
use clap::Parser;
use clap::Subcommand;
use codex_app_server_protocol_types::AccountLoginCompletedNotification;
use codex_app_server_protocol_types::ClientInfo;
use codex_app_server_protocol_types::ClientRequest;
use codex_app_server_protocol_types::CommandExecutionApprovalDecision;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalParams;
use codex_app_server_protocol_types::CommandExecutionRequestApprovalResponse;
use codex_app_server_protocol_types::DynamicToolCallOutputContentItem;
use codex_app_server_protocol_types::DynamicToolCallResponse;
use codex_app_server_protocol_types::DynamicToolSpec;
use codex_app_server_protocol_types::FileChangeApprovalDecision;
use codex_app_server_protocol_types::FileChangeRequestApprovalParams;
use codex_app_server_protocol_types::FileChangeRequestApprovalResponse;
use codex_app_server_protocol_types::GetAccountRateLimitsResponse;
use codex_app_server_protocol_types::InitializeCapabilities;
use codex_app_server_protocol_types::InitializeParams;
use codex_app_server_protocol_types::InitializeResponse;
use codex_app_server_protocol_types::JSONRPCMessage;
use codex_app_server_protocol_types::JSONRPCError;
use codex_app_server_protocol_types::JSONRPCErrorError;
use codex_app_server_protocol_types::JSONRPCNotification;
use codex_app_server_protocol_types::JSONRPCRequest;
use codex_app_server_protocol_types::JSONRPCResponse;
use codex_app_server_protocol_types::LoginAccountResponse;
use codex_app_server_protocol_types::McpServerElicitationAction;
use codex_app_server_protocol_types::McpServerElicitationRequestResponse;
use codex_app_server_protocol_types::ModelListParams;
use codex_app_server_protocol_types::ModelListResponse;
use codex_app_server_protocol_types::RequestId;
use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::ServerRequest;
use codex_app_server_protocol_types::ThreadDecrementElicitationParams;
use codex_app_server_protocol_types::ThreadDecrementElicitationResponse;
use codex_app_server_protocol_types::ThreadIncrementElicitationParams;
use codex_app_server_protocol_types::ThreadIncrementElicitationResponse;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::ThreadListParams;
use codex_app_server_protocol_types::ThreadListResponse;
use codex_app_server_protocol_types::ThreadResumeParams;
use codex_app_server_protocol_types::ThreadResumeResponse;
use codex_app_server_protocol_types::ThreadStartParams;
use codex_app_server_protocol_types::ThreadStartResponse;
use codex_app_server_protocol_types::TurnStartParams;
use codex_app_server_protocol_types::TurnStartResponse;
use codex_app_server_protocol_types::TurnStatus;
use codex_app_server_protocol_types::UserInput as V2UserInput;
use codex_app_server_protocol_types::ToolRequestUserInputParams;
#[cfg(windows)]
use codex_app_server_transport::AppServerTransport;
use codex_core::config::Config;
use codex_otel::OtelProvider;
use codex_otel::current_span_w3c_trace_context;
use codex_protocol::dynamic_tools::normalize_dynamic_tool_specs;
use codex_protocol::protocol::W3cTraceContext;
use codex_utils_cli::CliConfigOverrides;
use futures::SinkExt;
use futures::StreamExt;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;
use tracing::info_span;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use url::Url;
use uuid::Uuid;

mod process;
mod request_user_input;

use process::add_codex_parent_to_path;
#[cfg(windows)]
use process::build_serve_command;
#[cfg(windows)]
use process::listener_pids_on_port;
#[cfg(windows)]
use process::listeners_after_grace;
#[cfg(windows)]
use process::preflight_serve_restart;
#[cfg(windows)]
use process::runtime_dir;
#[cfg(windows)]
use process::start_prepared_serve;
#[cfg(windows)]
use process::terminate_process;

const NOTIFICATIONS_TO_OPT_OUT: &[&str] = &[
    // Raw command/exec output is distinct from item/commandExecution/outputDelta,
    // which stream_turn uses for live turn output.
    "command/exec/outputDelta",
    "item/agentMessage/delta",
    "item/plan/delta",
    "item/reasoning/summaryTextDelta",
    "item/reasoning/textDelta",
];
const APP_SERVER_GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
const APP_SERVER_FORCED_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(windows)]
const APP_SERVER_RESTART_TIMEOUT: Duration = Duration::from_secs(30);
const APP_SERVER_GRACEFUL_SHUTDOWN_POLL_INTERVAL: Duration = Duration::from_millis(100);
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
const FINITE_CLEANUP_TIMEOUT: Duration = Duration::from_millis(250);
const PROMPT_POLL_INTERVAL: Duration = Duration::from_millis(25);
// Match the server transport's queue depth, and leave room for one notification
// at the largest existing per-message limit (64 MiB for WebSocket, 32 MiB for stdio).
const MAX_PENDING_NOTIFICATIONS: usize = 128;
const MAX_PENDING_NOTIFICATION_WIRE_BYTES: usize = 64 << 20;
// Retain bounded evidence for de-duplication, not for rendering deltas.
const MAX_STREAMED_OUTPUT_ITEMS: usize = 128;
const MAX_STREAMED_OUTPUT_PREFIX_BYTES: usize = 64 << 20;
const DEFAULT_ANALYTICS_ENABLED: bool = true;
const OTEL_SERVICE_NAME: &str = "codex-app-server-test-client";
const TRACE_DISABLED_MESSAGE: &str =
    "Not enabled - enable tracing in $CODEX_HOME/config.toml to get a trace URL!";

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
    ///   `--config 'model_providers.mock.base_url="http://localhost:4010/v2"'`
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

async fn run_command(cli: Cli, budget: Option<FiniteCommand>) -> Result<()> {
    let deadline = budget.as_ref().map(|budget| budget.deadline);
    anyhow::ensure!(
        deadline.is_none_or(|deadline| Instant::now() < deadline),
        "finite command deadline expired before setup"
    );
    let Cli {
        codex_bin,
        url,
        config_overrides,
        dynamic_tools,
        command,
        ..
    } = cli;

    let resolve_endpoint = |codex_bin, url| {
        let endpoint = resolve_endpoint(codex_bin, url)?;
        Ok::<_, anyhow::Error>(match &budget {
            Some(budget) => Endpoint::Budgeted(Box::new(endpoint), budget.clone()),
            None => endpoint,
        })
    };

    match command {
        CliCommand::Serve { listen, kill } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "serve")?;
            let codex_bin = codex_bin.unwrap_or_else(|| PathBuf::from("codex"));
            serve(&codex_bin, &config_overrides, &listen, kill)
        }
        CliCommand::SendMessage { user_message } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "send-message")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            send_message(&endpoint, &config_overrides, user_message).await
        }
        CliCommand::SendMessageV2 {
            experimental_api,
            user_message,
        } => {
            let endpoint = resolve_endpoint(codex_bin, url)?;
            send_message_v2_endpoint(
                &endpoint,
                &config_overrides,
                user_message,
                experimental_api,
                &dynamic_tools,
            )
            .await
        }
        CliCommand::ResumeMessageV2 {
            thread_id,
            user_message,
        } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "resume-message-v2")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            resume_message_v2(&endpoint, &config_overrides, thread_id, user_message).await
        }
        CliCommand::ThreadResume { thread_id } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-resume")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            thread_resume_follow(&endpoint, &config_overrides, thread_id).await
        }
        CliCommand::Watch => {
            ensure_dynamic_tools_unused(&dynamic_tools, "watch")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            watch(&endpoint, &config_overrides).await
        }
        CliCommand::TestLogin { device_code } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "test-login")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            test_login(&endpoint, &config_overrides, device_code).await
        }
        CliCommand::GetAccountRateLimits => {
            ensure_dynamic_tools_unused(&dynamic_tools, "get-account-rate-limits")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            get_account_rate_limits(&endpoint, &config_overrides).await
        }
        CliCommand::ModelList => {
            ensure_dynamic_tools_unused(&dynamic_tools, "model-list")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            model_list(&endpoint, &config_overrides).await
        }
        CliCommand::ThreadList { limit } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-list")?;
            let endpoint = resolve_endpoint(codex_bin, url)?;
            thread_list(&endpoint, &config_overrides, limit).await
        }
        CliCommand::ThreadIncrementElicitation { thread_id } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-increment-elicitation")?;
            let url = resolve_shared_websocket_url(codex_bin, url, "thread-increment-elicitation")?;
            thread_increment_elicitation(&url, thread_id)
        }
        CliCommand::ThreadDecrementElicitation {
            thread_id,
            lease_id,
        } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-decrement-elicitation")?;
            let url = resolve_shared_websocket_url(codex_bin, url, "thread-decrement-elicitation")?;
            thread_decrement_elicitation(&url, thread_id, lease_id)
        }
        CliCommand::ThreadHoldElicitation {
            thread_id,
            hold_seconds,
        } => {
            ensure_dynamic_tools_unused(&dynamic_tools, "thread-hold-elicitation")?;
            let url = resolve_shared_websocket_url(codex_bin, url, "thread-hold-elicitation")?;
            thread_hold_elicitation(&url, thread_id, hold_seconds)
        }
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




#[cfg(not(windows))]
fn serve(_codex_bin: &Path, _config_overrides: &[String], _listen: &str, _kill: bool) -> Result<()> {
    bail!("serve is only supported on Windows; connect to an existing server with --url")
}

#[cfg(windows)]
fn serve(codex_bin: &Path, config_overrides: &[String], listen: &str, kill: bool) -> Result<()> {
    let restart_port = if kill {
        let transport = AppServerTransport::from_listen_url(listen)
            .context("invalid restart listener; existing listeners were not changed")?;
        let AppServerTransport::WebSocket { bind_address } = transport else {
            bail!("serve --kill requires a WebSocket listener (ws://IP:PORT)");
        };
        // This launcher does not provide WebSocket authentication options.
        // Refuse the same invalid bind that the selected server would reject.
        codex_app_server_transport::validate_websocket_listener(
            bind_address,
            &codex_app_server_transport::auth::WebsocketAuthPolicy::default(),
        )
        .context("invalid restart listener; existing listeners were not changed")?;
        CliConfigOverrides {
            raw_overrides: config_overrides.to_vec(),
        }
        .parse_overrides()
        .map_err(|error| anyhow::anyhow!("invalid restart config override; existing listeners were not changed: {error}"))?;
        Some(bind_address.port())
    } else {
        None
    };

    let runtime_path = runtime_dir();
    fs::create_dir_all(&runtime_path)
        .with_context(|| format!("failed to create runtime dir {}", runtime_path.display()))?;
    let log_path = runtime_path.join("app-server.log");
    let mut command = build_serve_command(codex_bin, config_overrides, listen)?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("failed to open log file {}", log_path.display()))?;
    let log_file_stderr = log_file
        .try_clone()
        .with_context(|| format!("failed to clone log file handle {}", log_path.display()))?;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_file_stderr));

    let restart_deadline = Instant::now() + APP_SERVER_RESTART_TIMEOUT;
    let child = start_prepared_serve(
        kill,
        || preflight_serve_restart(codex_bin, config_overrides, listen, restart_deadline),
        || match restart_port {
            Some(port) => kill_listeners_on_same_port(port, restart_deadline),
            None => Ok(()),
        },
        || {
            if kill && Instant::now() >= restart_deadline {
                bail!("restart operation deadline expired before spawn");
            }
            command
                .spawn()
                .with_context(|| format!("failed to start `{}` app-server", codex_bin.display()))
        },
    )?;

    let pid = child.id();

    println!("spawned codex app-server (readiness not checked)");
    println!("listen: {listen}");
    println!("pid: {pid} (app-server process)");
    println!("log: {}", log_path.display());

    Ok(())
}

#[cfg(windows)]
fn kill_listeners_on_same_port(port: u16, deadline: Instant) -> Result<()> {
    let pids = listener_pids_on_port(port, deadline)?;
    if pids.is_empty() {
        return Ok(());
    }

    let grace_deadline = Instant::now() + Duration::from_millis(300);
    for pid in pids {
        println!("killing listener pid {pid} on port {port}");
        let _ = terminate_process(pid, false, deadline)?;
    }

    let remaining = listeners_after_grace(
        || listener_pids_on_port(port, deadline),
        grace_deadline,
        deadline,
        thread::sleep,
    )?;
    if remaining.is_empty() {
        return Ok(());
    }
    for pid in remaining {
        println!("force killing remaining listener pid {pid} on port {port}");
        let status = terminate_process(pid, true, deadline)?;
        if !status.success() {
            bail!("failed to force terminate listener pid {pid}: {status}");
        }
    }
    if !listener_pids_on_port(port, deadline)?.is_empty() {
        bail!("port {port} still has listeners after restart cleanup");
    }
    Ok(())
}

struct SendMessagePolicies<'a> {
    command_name: &'static str,
    experimental_api: bool,
    dynamic_tools: &'a Option<Vec<DynamicToolSpec>>,
}

async fn send_message(
    endpoint: &Endpoint,
    config_overrides: &[String],
    user_message: String,
) -> Result<()> {
    let dynamic_tools = None;
    send_message_v2_with_policies(
        endpoint,
        config_overrides,
        user_message,
        SendMessagePolicies {
            command_name: "send-message",
            experimental_api: false,
            dynamic_tools: &dynamic_tools,
        },
    )
    .await
}


async fn send_message_v2_endpoint(
    endpoint: &Endpoint,
    config_overrides: &[String],
    user_message: String,
    experimental_api: bool,
    dynamic_tools_arg: &Option<String>,
) -> Result<()> {
    if dynamic_tools_arg.is_some() && !experimental_api {
        bail!("--dynamic-tools requires --experimental-api for send-message-v2");
    }
    let dynamic_tools = until(endpoint.deadline(), parse_dynamic_tools_arg(dynamic_tools_arg))
        .await
        .context("load dynamic tools within the finite command budget")?;

    send_message_v2_with_policies(
        endpoint,
        config_overrides,
        user_message,
        SendMessagePolicies {
            command_name: "send-message-v2",
            experimental_api,
            dynamic_tools: &dynamic_tools,
        },
    )
    .await
}

async fn resume_message_v2(
    endpoint: &Endpoint,
    config_overrides: &[String],
    thread_id: String,
    user_message: String,
) -> Result<()> {
    with_client("resume-message-v2", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let resume_response = client.thread_resume(ThreadResumeParams {
            thread_id,
            ..Default::default()
        })?;
        client.output.line(format_args!("< thread/resume: {}", resume_response.thread.id))?;

        let turn_response = client.turn_start(TurnStartParams {
            thread_id: resume_response.thread.id.clone(),
            client_user_message_id: None,
            input: vec![V2UserInput::Text {
                text: user_message,
                text_elements: Vec::new(),
            }],
            ..Default::default()
        })?;
        client.output.line(format_args!("< turn/start: {}", turn_response.turn.id))?;

        client.stream_turn(&resume_response.thread.id, &turn_response.turn.id)?;

        Ok(())
    })
    .await
}

async fn thread_resume_follow(
    endpoint: &Endpoint,
    config_overrides: &[String],
    thread_id: String,
) -> Result<()> {
    with_client("thread-resume", endpoint, config_overrides, |client| {
        client.observe_only = true;
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let resume_response = client.thread_resume(ThreadResumeParams {
            thread_id,
            ..Default::default()
        })?;
        client.output.line(format_args!("< thread/resume: {}", resume_response.thread.id))?;
        client.output.line(format_args!("< streaming notifications until process is terminated"))?;

        client.stream_notifications_forever()
    })
    .await
}

async fn watch(endpoint: &Endpoint, config_overrides: &[String]) -> Result<()> {
    with_client("watch", endpoint, config_overrides, |client| {
        client.observe_only = true;
        client.wire_dump = true;
        let initialize = client.initialize_with_notifications(true, &[])?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;
        client.output.line(format_args!("< streaming inbound messages until process is terminated"))?;

        client.stream_notifications_forever()
    })
    .await
}




async fn send_message_v2_with_policies(
    endpoint: &Endpoint,
    config_overrides: &[String],
    user_message: String,
    policies: SendMessagePolicies<'_>,
) -> Result<()> {
    with_client(
        policies.command_name,
        endpoint,
        config_overrides,
        |client| {
            let initialize = client.initialize_with_experimental_api(policies.experimental_api)?;
            client.output.line(format_args!("< initialize response: {initialize:?}"))?;

            let thread_response = client.thread_start(ThreadStartParams {
                dynamic_tools: policies.dynamic_tools.clone(),
                ..Default::default()
            })?;
            client.output.line(format_args!("< thread/start: {}", thread_response.thread.id))?;
            let turn_params = TurnStartParams {
                thread_id: thread_response.thread.id.clone(),
                client_user_message_id: None,
                input: vec![V2UserInput::Text {
                    text: user_message,
                    // Test client sends plain text without UI element ranges.
                    text_elements: Vec::new(),
                }],
                ..Default::default()
            };

            let turn_response = client.turn_start(turn_params)?;
            client.output.line(format_args!("< turn/start: {}", turn_response.turn.id))?;

            client.stream_turn(&thread_response.thread.id, &turn_response.turn.id)?;

            Ok(())
        },
    )
    .await
}


async fn test_login(
    endpoint: &Endpoint,
    config_overrides: &[String],
    device_code: bool,
) -> Result<()> {
    with_client("test-login", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let login_response = if device_code {
            client.login_account_chatgpt_device_code()?
        } else {
            client.login_account_chatgpt()?
        };
        client.output.line(format_args!("< account/login/start response: {login_response:?}"))?;
        let login_id = match login_response {
            LoginAccountResponse::Chatgpt { login_id, auth_url } => {
                client.output.line(format_args!("Open the following URL in your browser to continue:\n{auth_url}"))?;
                login_id
            }
            LoginAccountResponse::ChatgptDeviceCode {
                login_id,
                verification_url,
                user_code,
            } => {
                client.output.line(format_args!(
                    "Open the following URL and enter the code to continue:\n{verification_url}\n\nCode: {user_code}"
                ))?;
                login_id
            }
            _ => bail!("expected chatgpt login response"),
        };

        let completion = client.wait_for_account_login_completion(&login_id)?;
        client.output.line(format_args!("< account/login/completed notification: {completion:?}"))?;

        if completion.success {
            client.output.line(format_args!("Login succeeded."))?;
            Ok(())
        } else {
            bail!(
                "login failed: {}",
                completion
                    .error
                    .as_deref()
                    .unwrap_or("unknown error from account/login/completed")
            );
        }
    })
    .await
}

async fn get_account_rate_limits(endpoint: &Endpoint, config_overrides: &[String]) -> Result<()> {
    with_client(
        "get-account-rate-limits",
        endpoint,
        config_overrides,
        |client| {
            let initialize = client.initialize()?;
            client.output.line(format_args!("< initialize response: {initialize:?}"))?;

            let response = client.get_account_rate_limits()?;
            client.output.line(format_args!("< account/rateLimits/read response: {response:?}"))?;

            Ok(())
        },
    )
    .await
}

async fn model_list(endpoint: &Endpoint, config_overrides: &[String]) -> Result<()> {
    with_client("model-list", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let response = client.model_list(ModelListParams::default())?;
        client.output.line(format_args!("< model/list response: {response:?}"))?;

        Ok(())
    })
    .await
}

async fn thread_list(endpoint: &Endpoint, config_overrides: &[String], limit: u32) -> Result<()> {
    with_client("thread-list", endpoint, config_overrides, |client| {
        let initialize = client.initialize()?;
        client.output.line(format_args!("< initialize response: {initialize:?}"))?;

        let response = client.thread_list(ThreadListParams {
            project_id: None,
            cursor: None,
            limit: Some(limit),
            sort_key: None,
            sort_direction: None,
            model_providers: None,
            source_kinds: None,
            archived: None,
            parent_thread_id: None,
            ancestor_thread_id: None,
            cwd: None,
            use_state_db_only: None,
            search_term: None,
        })?;
        client.output.line(format_args!("< thread/list response: {response:?}"))?;

        Ok(())
    })
    .await
}

async fn with_client<T>(
    command_name: &'static str,
    endpoint: &Endpoint,
    config_overrides: &[String],
    f: impl FnOnce(&mut CodexClient) -> Result<T>,
) -> Result<T> {
    let deadline = endpoint.deadline();
    let tracing = until(deadline, TestClientTracing::initialize(config_overrides))
        .await
        .context("initialize command configuration and telemetry")?;
    let command_span = info_span!(
        "app_server_test_client.command",
        otel.kind = "client",
        otel.name = command_name,
        app_server_test_client.command = command_name,
    );
    let trace_summary = command_span.in_scope(|| TraceSummary::capture(tracing.traces_enabled));
    let output = CommandOutput::new(deadline);
    let mut client = None;
    let result = command_span.in_scope(|| {
        let mut connected = CodexClient::connect(endpoint, config_overrides)?;
        connected.output = output.clone();
        let client = client.insert(connected);
        match deadline {
            Some(deadline) => client.with_operation_deadline(deadline, f)
                .context("finite command failed; remote turn cancellation was not confirmed and it may still be running; do not automatically resubmit"),
            None => f(client),
        }
    });
    // A successful operation and its required stdout are settled before any
    // transport or telemetry teardown can consume time.
    let displayed = output.finish();
    let settled = result.is_ok() && displayed.is_ok();
    let cleanup_deadline = match endpoint {
        Endpoint::Budgeted(_, budget) => {
            if settled {
                budget.confirm();
            }
            Some((Instant::now() + FINITE_CLEANUP_TIMEOUT).min(budget.cleanup_limit()))
        }
        _ if !settled => Some(Instant::now() + FINITE_CLEANUP_TIMEOUT),
        _ => None,
    };
    if let Some(client) = &mut client {
        client.shutdown_deadline = cleanup_deadline;
    }
    drop(client);
    let diagnostic_output = output.with_deadline(cleanup_deadline);
    let diagnostics = print_trace_summary(&diagnostic_output, &trace_summary)
        .and_then(|()| diagnostic_output.finish());
    drop(command_span);
    if let Some(otel) = tracing.otel_provider {
        // Telemetry must not turn an already settled finite operation into a timeout.
        match until(cleanup_deadline, async { Ok(otel.shutdown().await) }).await {
            Ok(report) if !report.is_complete() => {
                tracing::warn!(target: "otel_shutdown", ?report, "OpenTelemetry shutdown incomplete");
            }
            Err(_) => {
                tracing::warn!(target: "otel_shutdown", "OpenTelemetry shutdown not confirmed by command deadline");
            }
            Ok(_) => {}
        }
    }
    // Don't obscure the operation error with an additional display failure.
    let value = result?;
    displayed?;
    if deadline.is_some() {
        if let Err(error) = diagnostics {
            tracing::warn!(%error, "finite command diagnostic output incomplete");
        }
    } else {
        diagnostics?;
    }
    Ok(value)
}

fn thread_increment_elicitation(url: &str, thread_id: String) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");

    let response = client.thread_increment_elicitation(ThreadIncrementElicitationParams {
        thread_id,
        hold_dispatch: false,
    })?;
    println!("< thread/incrementElicitation response: {response:?}");

    Ok(())
}

fn thread_decrement_elicitation(url: &str, thread_id: String, lease_id: String) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");

    let response = client.thread_decrement_elicitation(ThreadDecrementElicitationParams {
        thread_id,
        lease_id,
    })?;
    println!("< thread/decrementElicitation response: {response:?}");

    Ok(())
}

fn thread_hold_elicitation(url: &str, thread_id: String, hold_seconds: u64) -> Result<()> {
    let endpoint = Endpoint::ConnectWs(url.to_string());
    let mut client = CodexClient::connect(&endpoint, &[])?;
    client.observe_only = true;

    let initialize = client.initialize()?;
    println!("< initialize response: {initialize:?}");
    let hold_duration = Duration::from_secs(hold_seconds);
    // Check before acquiring a lease that could not be held as requested.
    Instant::now()
        .checked_add(hold_duration)
        .context("hold duration is too large")?;
    let response = client.thread_increment_elicitation(ThreadIncrementElicitationParams {
        thread_id: thread_id.clone(),
        hold_dispatch: false,
    })?;
    println!("< thread/incrementElicitation response: {response:?}");
    client.service_lease_connection(hold_duration)?;
    let response = client.thread_decrement_elicitation(ThreadDecrementElicitationParams {
        thread_id,
        lease_id: response.lease_id,
    })?;
    println!("< thread/decrementElicitation response: {response:?}");
    Ok(())
}


fn ensure_dynamic_tools_unused(dynamic_tools: &Option<String>, command: &str) -> Result<()> {
    if dynamic_tools.is_some() {
        bail!(
            "dynamic tools are only supported for v2 thread/start; remove --dynamic-tools for {command} or use send-message-v2"
        );
    }
    Ok(())
}

async fn parse_dynamic_tools_arg(dynamic_tools: &Option<String>) -> Result<Option<Vec<DynamicToolSpec>>> {
    let Some(raw_arg) = dynamic_tools.as_deref() else {
        return Ok(None);
    };

    let raw_json = if let Some(path) = raw_arg.strip_prefix('@') {
        tokio::fs::read_to_string(Path::new(path))
            .await
            .with_context(|| format!("read dynamic tools file {path}"))?
    } else {
        raw_arg.to_string()
    };

    let value: Value = serde_json::from_str(&raw_json).context("parse dynamic tools JSON")?;
    let values = match value {
        Value::Array(values) => values,
        Value::Object(_) => vec![value],
        _ => bail!("dynamic tools JSON must be an object or array"),
    };
    let tools = normalize_dynamic_tool_specs(values).context("decode dynamic tools")?;

    Ok(Some(tools))
}

enum WebSocketOperation {
    Read(Option<Instant>, bool, mpsc::Sender<Result<Option<Message>>>),
    Send(Message, Option<Instant>, mpsc::Sender<Result<()>>),
}

/// Own the async socket and runtime together so connection cancellation closes
/// the socket, including during proxy, TLS, and HTTP handshakes. The rest of the
/// interactive client keeps its synchronous request/response interface.
struct BlockingWebSocket {
    operations: Option<mpsc::Sender<WebSocketOperation>>,
    worker: Option<thread::JoinHandle<()>>,
}

impl BlockingWebSocket {
    fn connect(url: &str, deadline: Option<Instant>) -> Result<Self> {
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
                                            Url::parse(&target).ok()?.join(location).ok()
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

    fn read(&self, deadline: Option<Instant>, poll: bool) -> Result<Option<Message>> {
        let (response, receiver) = mpsc::channel();
        self.operations
            .as_ref()
            .context("websocket worker closed")?
            .send(WebSocketOperation::Read(deadline, poll, response))
            .context("websocket worker stopped")?;
        receiver.recv().context("websocket read worker stopped")?
    }

    fn send(&self, message: Message, deadline: Option<Instant>) -> Result<()> {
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

// Keep native writes outside the protocol/command caller. An in-flight OS
// write may not be interruptible (e.g. a descendant retains the pipe), so do
// not join its owner on deadline expiry and never retry an uncertain write.
struct WriteWorker {
    jobs: mpsc::SyncSender<WriteJob>,
}

type WriteReceipt = mpsc::Receiver<std::io::Result<()>>;

struct WriteJob {
    bytes: Vec<u8>,
    deadline: Instant,
    completed: mpsc::Sender<std::io::Result<()>>,
}

impl WriteWorker {
    fn new(mut writer: impl Write + Send + 'static, capacity: usize) -> Self {
        let (jobs, incoming) = mpsc::sync_channel::<WriteJob>(capacity);
        thread::spawn(move || {
            for WriteJob {
                bytes,
                deadline,
                completed,
            } in incoming
            {
                let result = write_before_deadline(&mut writer, &bytes, deadline);
                let failed = result.is_err();
                if completed.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Self { jobs }
    }

    fn submit(&self, bytes: Vec<u8>, deadline: Instant) -> Result<WriteReceipt> {
        anyhow::ensure!(Instant::now() < deadline, "write deadline expired before IO");
        let (completed, receipt) = mpsc::channel();
        self.jobs
            .try_send(WriteJob { bytes, deadline, completed })
            .map_err(|_| anyhow::anyhow!("write worker unavailable"))?;
        Ok(receipt)
    }

    fn write(&self, bytes: Vec<u8>, deadline: Instant) -> Result<()> {
        wait_for_write(self.submit(bytes, deadline)?, deadline)
    }
}

fn write_before_deadline(
    writer: &mut impl Write,
    mut bytes: &[u8],
    deadline: Instant,
) -> std::io::Result<()> {
    let check = || {
        if Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "write deadline expired before IO",
            ));
        }
        Ok(())
    };
    while !bytes.is_empty() {
        check()?;
        match writer.write(bytes) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
    check()?;
    writer.flush()
}

fn wait_for_write(receipt: WriteReceipt, deadline: Instant) -> Result<()> {
    receipt
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .context("write deadline expired or writer stopped")?
        .context("write or flush failed")
}

const DISPLAY_CHUNK_BYTES: usize = 16 * 1024;
const DISPLAY_QUEUE_CHUNKS: usize = 8;

#[derive(Default)]
struct BufferedOutput {
    writer: std::cell::OnceCell<WriteWorker>,
    pending: std::cell::RefCell<VecDeque<WriteReceipt>>,
    failed: std::cell::Cell<bool>,
}

impl BufferedOutput {
    fn enqueue(&self, text: String, deadline: Instant) -> Result<()> {
        let mut pending = self.pending.borrow_mut();
        while let Some(receipt) = pending.front() {
            match receipt.try_recv() {
                Ok(result) => {
                    pending.pop_front();
                    result.context("write or flush failed")?;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(error) => return Err(error).context("command display worker stopped"),
            }
        }
        if pending.len() == DISPLAY_QUEUE_CHUNKS {
            let receipt = pending.pop_front().expect("the display queue is full");
            wait_for_write(receipt, deadline)?;
        }
        let writer = self.writer.get_or_init(|| WriteWorker::new(std::io::stdout(), DISPLAY_QUEUE_CHUNKS));
        pending.push_back(writer.submit(text.into_bytes(), deadline)?);
        Ok(())
    }

    fn finish(&self, deadline: Option<Instant>) -> Result<()> {
        for receipt in self.pending.borrow_mut().drain(..) {
            match deadline {
                Some(deadline) => wait_for_write(receipt, deadline)?,
                None => receipt.recv().context("command display worker stopped")?
                    .context("write or flush failed")?,
            }
        }
        Ok(())
    }

    fn guard(&self, operation: impl FnOnce() -> Result<()>) -> Result<()> {
        anyhow::ensure!(!self.failed.get(), "command display failed; not retrying stdout");
        let result = operation();
        if result.is_err() {
            // An uncertain native write must not be followed by a new writer
            // or a synchronous fallback on the same stream.
            self.failed.set(true);
        }
        result
    }
}

struct DisplayChunk<'a> {
    output: &'a BufferedOutput,
    deadline: Instant,
    text: String,
    error: Option<anyhow::Error>,
}

impl DisplayChunk<'_> {
    fn enqueue(&mut self) -> Result<()> {
        if !self.text.is_empty() {
            self.output.enqueue(std::mem::take(&mut self.text), self.deadline)?;
        }
        Ok(())
    }
}

impl std::fmt::Write for DisplayChunk<'_> {
    fn write_str(&mut self, mut text: &str) -> std::fmt::Result {
        while !text.is_empty() {
            let room = DISPLAY_CHUNK_BYTES - self.text.len();
            let end = text.floor_char_boundary(room);
            if end == 0 {
                if let Err(error) = self.enqueue() {
                    self.error = Some(error);
                    return Err(std::fmt::Error);
                }
            } else {
                self.text.push_str(&text[..end]);
                text = &text[end..];
            }
        }
        Ok(())
    }
}

#[derive(Clone, Default)]
struct CommandOutput {
    buffered: std::rc::Rc<BufferedOutput>,
    deadline: Option<Instant>,
}

impl CommandOutput {
    fn new(deadline: Option<Instant>) -> Self {
        Self { deadline, ..Self::default() }
    }

    fn with_deadline(&self, deadline: Option<Instant>) -> Self {
        Self { buffered: self.buffered.clone(), deadline }
    }

    fn write(&self, args: std::fmt::Arguments<'_>) -> Result<()> {
        self.buffered.guard(|| {
            if let Some(deadline) = self.deadline {
                // Render without waiting for each native write. Once bounded
                // staging is full, backpressure lasts at most until the deadline.
                let mut chunk = DisplayChunk {
                    output: &self.buffered,
                    deadline,
                    text: String::new(),
                    error: None,
                };
                std::fmt::Write::write_fmt(&mut chunk, args)
                    .map_err(|error| chunk.error.take().unwrap_or_else(|| error.into()))?;
                return chunk.enqueue().context("write command display to stdout");
            }
            let mut stdout = std::io::stdout().lock();
            stdout.write_fmt(args)?;
            stdout.flush()?;
            Ok(())
        })
    }

    fn line(&self, args: std::fmt::Arguments<'_>) -> Result<()> {
        self.write(format_args!("{args}\n"))
    }

    fn lines(&self, prefix: &str, payload: &str) -> Result<()> {
        for line in payload.lines() {
            self.write(format_args!("{prefix}{line}\n"))?;
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        self.buffered.guard(|| self.buffered.finish(self.deadline))
            .context("finish command display to stdout")
    }
}

struct StdioLineReader {
    lines: mpsc::Receiver<std::io::Result<String>>,
}

impl From<BufReader<ChildStdout>> for StdioLineReader {
    fn from(mut stdout: BufReader<ChildStdout>) -> Self {
        let (sender, lines) = mpsc::sync_channel(1);
        // A descendant can retain the pipe after the direct child is killed.
        // Keep native reads detached, but bound read-ahead and caller waiting.
        thread::spawn(move || {
            loop {
                let mut line = String::new();
                let result = std::io::Read::take(&mut stdout, 32 * 1024 * 1024 + 1)
                    .read_line(&mut line)
                    .and_then(|bytes| {
                        if bytes == 0 {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                "codex app-server closed stdout",
                            ))
                        } else if line.len() > 32 * 1024 * 1024 {
                            Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "codex app-server stdout line exceeds 32 MiB",
                            ))
                        } else {
                            Ok(line)
                        }
                    });
                let failed = result.is_err();
                if sender.send(result).is_err() || failed {
                    break;
                }
            }
        });
        Self { lines }
    }
}

impl StdioLineReader {
    fn read(&self, deadline: Option<Instant>, poll: bool) -> Result<Option<String>> {
        if poll {
            return match self.lines.recv_timeout(PROMPT_POLL_INTERVAL) {
                Ok(result) => result.map(Some).context("failed to read from codex app-server"),
                Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
                Err(error) => Err(error).context("stdio reader stopped"),
            };
        }
        let result = match deadline {
            Some(deadline) => self
                .lines
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("stdio read operation deadline expired or reader stopped")?,
            None => self.lines.recv().context("stdio reader stopped")?,
        };
        result.map(Some).context("failed to read from codex app-server")
    }
}

enum ClientTransport {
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

struct PendingTerminalPrompt {
    request_id: RequestId,
    params: ToolRequestUserInputParams,
    wire_bytes: usize,
}

struct ActiveTerminalPrompt {
    request_id: RequestId,
    wire_bytes: usize,
    thread_id: String,
    turn_id: String,
    prompt: request_user_input::Prompt,
    retired: bool,
}

struct CodexClient {
    transport: ClientTransport,
    shutdown_grace: Duration,
    shutdown_deadline: Option<Instant>,
    operation_deadline: Option<Instant>,
    noninteractive: bool,
    observe_only: bool,
    output: CommandOutput,
    pending_prompts: VecDeque<PendingTerminalPrompt>,
    pending_prompt_wire_bytes: usize,
    active_prompt: Option<ActiveTerminalPrompt>,
    wire_dump: bool,
    pending_notifications: VecDeque<(JSONRPCNotification, usize)>,
    pending_notification_wire_bytes: usize,
    command_approval_count: usize,
}



impl CodexClient {
    fn connect(endpoint: &Endpoint, config_overrides: &[String]) -> Result<Self> {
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
    fn with_operation_deadline<T>(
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
        let previous_output = self.output.clone();
        self.output.deadline = Some(deadline);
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
                tracing::warn!(%error, "operation watchdog cleanup incomplete");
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

    fn check_operation_deadline(&self) -> Result<()> {
        if self
            .operation_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            bail!("smoke operation deadline expired before further IO");
        }
        Ok(())
    }


    fn initialize(&mut self) -> Result<InitializeResponse> {
        self.initialize_with_experimental_api(/*experimental_api*/ true)
    }

    fn initialize_with_experimental_api(
        &mut self,
        experimental_api: bool,
    ) -> Result<InitializeResponse> {
        self.initialize_with_notifications(experimental_api, NOTIFICATIONS_TO_OPT_OUT)
    }

    fn initialize_with_notifications(
        &mut self,
        experimental_api: bool,
        notifications_to_opt_out: &[&str],
    ) -> Result<InitializeResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::Initialize {
            request_id: request_id.clone(),
            params: InitializeParams {
                client_info: ClientInfo {
                    name: "codex-toy-app-server".to_string(),
                    title: Some("Codex Toy App Server".to_string()),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                },
                capabilities: Some(InitializeCapabilities {
                    experimental_api,
                    request_attestation: false,
                    opt_out_notification_methods: (!notifications_to_opt_out.is_empty()).then(
                        || notifications_to_opt_out.iter().map(|method| (*method).to_string()).collect(),
                    ),
                    mcp_server_openai_form_elicitation: false,
                    file_change_effects: false,
                    stdio_reattach: false,
                }),
            },
        };

        self.with_operation_deadline(Instant::now() + RPC_TIMEOUT, |client| {
            let response: InitializeResponse =
                client.send_request(request, request_id, "initialize")?;
            // Complete the initialize handshake within the same IO budget.
            client.write_jsonrpc_message(JSONRPCMessage::Notification(JSONRPCNotification {
                method: "initialized".to_string(),
                params: None,
            }))?;
            Ok(response)
        })
    }

    fn thread_start(&mut self, params: ThreadStartParams) -> Result<ThreadStartResponse> {
        if params
            .dynamic_tools
            .as_ref()
            .is_some_and(|tools| !tools.is_empty())
        {
            let warning = "dynamic tools are registered only; this client does not execute dynamic tool calls";
            if let Some(deadline) = self.operation_deadline
                && self.noninteractive
            {
                WriteWorker::new(std::io::stderr(), 1)
                    .write(format!("{warning}\n").into_bytes(), deadline)
                    .context("write dynamic tool registration warning")?;
            } else {
                eprintln!("{warning}");
            }
        }
        let request_id = self.request_id();
        let request = ClientRequest::ThreadStart {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/start")
    }

    fn thread_resume(&mut self, params: ThreadResumeParams) -> Result<ThreadResumeResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadResume {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/resume")
    }

    fn turn_start(&mut self, params: TurnStartParams) -> Result<TurnStartResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::TurnStart {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "turn/start")
    }

    fn login_account_chatgpt(&mut self) -> Result<LoginAccountResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::LoginAccount {
            request_id: request_id.clone(),
            params: codex_app_server_protocol_types::LoginAccountParams::Chatgpt {
                app_brand: None,
                codex_streamlined_login: false,
                use_hosted_login_success_page: false,
            },
        };

        self.send_request(request, request_id, "account/login/start")
    }

    fn login_account_chatgpt_device_code(&mut self) -> Result<LoginAccountResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::LoginAccount {
            request_id: request_id.clone(),
            params: codex_app_server_protocol_types::LoginAccountParams::ChatgptDeviceCode,
        };

        self.send_request(request, request_id, "account/login/start")
    }

    fn get_account_rate_limits(&mut self) -> Result<GetAccountRateLimitsResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::GetAccountRateLimits {
            request_id: request_id.clone(),
            params: None,
        };

        self.send_request(request, request_id, "account/rateLimits/read")
    }

    fn model_list(&mut self, params: ModelListParams) -> Result<ModelListResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ModelList {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "model/list")
    }

    fn thread_list(&mut self, params: ThreadListParams) -> Result<ThreadListResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadList {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/list")
    }

    fn thread_increment_elicitation(
        &mut self,
        params: ThreadIncrementElicitationParams,
    ) -> Result<ThreadIncrementElicitationResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadIncrementElicitation {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/incrementElicitation")
    }

    fn thread_decrement_elicitation(
        &mut self,
        params: ThreadDecrementElicitationParams,
    ) -> Result<ThreadDecrementElicitationResponse> {
        let request_id = self.request_id();
        let request = ClientRequest::ThreadDecrementElicitation {
            request_id: request_id.clone(),
            params,
        };

        self.send_request(request, request_id, "thread/decrementElicitation")
    }

    fn wait_for_account_login_completion(
        &mut self,
        expected_login_id: &str,
    ) -> Result<AccountLoginCompletedNotification> {
        loop {
            let notification = self.next_notification()?;

            if let Ok(server_notification) = ServerNotification::try_from(notification) {
                match server_notification {
                    ServerNotification::AccountLoginCompleted(completion) => {
                        if completion.login_id.as_deref() == Some(expected_login_id) {
                            return Ok(completion);
                        }

                        self.output.line(format_args!(
                            "[ignoring account/login/completed for unexpected login_id: {:?}]",
                            completion.login_id
                        ))?;
                    }
                    ServerNotification::AccountRateLimitsUpdated(snapshot) => {
                        self.output.line(format_args!("< accountRateLimitsUpdated notification: {snapshot:?}"))?;
                    }
                    _ => {}
                }
            }
        }
    }

    fn stream_turn(&mut self, thread_id: &str, turn_id: &str) -> Result<()> {
        let mut streamed_output = HashMap::<String, Option<String>>::new();
        let mut prefix_bytes = 0;
        loop {
            let notification = self.next_notification()?;

            let Ok(server_notification) = ServerNotification::try_from(notification) else {
                continue;
            };

            match server_notification {
                ServerNotification::ThreadStarted(payload) => {
                    if payload.thread.id == thread_id {
                        self.output.line(format_args!("< thread/started: {}", payload.thread.id))?;
                    }
                }
                ServerNotification::TurnStarted(payload) => {
                    if payload.thread_id == thread_id && payload.turn.id == turn_id {
                        self.output.line(format_args!("< turn/started notification: {:?}", payload.turn.status))?;
                    }
                }
                ServerNotification::AgentMessageDelta(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id {
                        continue;
                    }
                    self.output.write(format_args!("{}", delta.delta))?;
                }
                ServerNotification::CommandExecutionOutputDelta(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id || delta.delta.is_empty() {
                        continue;
                    }
                    self.output.write(format_args!("{}", delta.delta))?;
                    if streamed_output.len() >= MAX_STREAMED_OUTPUT_ITEMS
                        && !streamed_output.contains_key(&delta.item_id)
                    {
                        continue;
                    }
                    let prefix = streamed_output.entry(delta.item_id).or_insert_with(|| Some(String::new()));
                    if let Some(text) = prefix.as_mut() {
                        if delta.delta.len() <= MAX_STREAMED_OUTPUT_PREFIX_BYTES - prefix_bytes {
                            text.push_str(&delta.delta);
                            prefix_bytes += delta.delta.len();
                        } else {
                            prefix_bytes -= text.len();
                            *prefix = None;
                        }
                    }
                }
                ServerNotification::TerminalInteraction(delta) => {
                    if delta.thread_id != thread_id || delta.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("[stdin sent: {}]", delta.stdin))?;
                }
                ServerNotification::ItemStarted(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("\n< item started: {}", payload.item.id()))?;
                }
                ServerNotification::ItemCompleted(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    if let ThreadItem::CommandExecution { id, aggregated_output, .. } = &payload.item {
                        let streamed = streamed_output.remove(id);
                        if let Some(Some(prefix)) = &streamed {
                            prefix_bytes -= prefix.len();
                        }
                        if let Some(output) = aggregated_output {
                            let remainder = match streamed.as_ref() {
                                Some(Some(prefix)) if prefix.starts_with(output.as_str()) => "",
                                Some(Some(prefix)) => {
                                    // Independently decoded/merged output is not always a prefix.
                                    // Keep the aggregate if overlap cannot be proved.
                                    output.strip_prefix(prefix.as_str()).unwrap_or(output)
                                }
                                _ => output.as_str(),
                            };
                            self.output.line(format_args!("{remainder}"))?;
                        }
                    } else if let ThreadItem::AgentMessage { text, .. } = &payload.item {
                        self.output.line(format_args!("{text}"))?;
                    }
                    self.output.line(format_args!("< item completed: {}", payload.item.id()))?;
                }
                ServerNotification::TurnCompleted(payload) => {
                    if payload.thread_id == thread_id && payload.turn.id == turn_id {
                        self.output.line(format_args!("\n< turn/completed notification: {:?}", payload.turn.status))?;
                        if payload.turn.status == TurnStatus::Failed
                            && let Some(error) = payload.turn.error.as_ref()
                        {
                            self.output.line(format_args!("[turn error] {}", error.message))?;
                        }
                        if payload.turn.status != TurnStatus::Completed {
                            bail!(
                                "turn {turn_id} ended with {:?}: {}",
                                payload.turn.status,
                                payload.turn.error.as_ref()
                                    .map(|error| error.message.as_str())
                                    .unwrap_or("no error details")
                            );
                        }
                        break;
                    }
                }
                ServerNotification::McpToolCallProgress(payload) => {
                    if payload.thread_id != thread_id || payload.turn_id != turn_id {
                        continue;
                    }
                    self.output.line(format_args!("< MCP tool progress: {}", payload.message))?;
                }
                _ => {
                    if self.wire_dump {
                        self.output.line(format_args!("[UNKNOWN SERVER NOTIFICATION] {server_notification:?}"))?;
                    }
                }
            }
        }

        Ok(())
    }


    fn stream_notifications_forever(&mut self) -> Result<()> {
        self.wire_dump = true;
        loop {
            let _ = self.next_notification()?;
        }
    }

    fn send_request<T>(
        &mut self,
        request: ClientRequest,
        request_id: RequestId,
        method: &str,
    ) -> Result<T>
    where
        T: DeserializeOwned,
    {
        let request_span = info_span!(
            "app_server_test_client.request",
            otel.kind = "client",
            otel.name = method,
            rpc.system = "jsonrpc",
            rpc.method = method,
            rpc.request_id = ?request_id,
        );
        request_span.in_scope(|| {
            self.with_operation_deadline(Instant::now() + RPC_TIMEOUT, |client| {
                client.write_request(&request)?;
                client.wait_for_response(request_id, method)
            })
        })
    }

    fn write_request(&mut self, request: &ClientRequest) -> Result<()> {
        let request_value = serde_json::to_value(request)?;
        let mut request: JSONRPCRequest = serde_json::from_value(request_value)
            .context("client request was not a valid JSON-RPC request")?;
        request.trace = current_span_w3c_trace_context();
        let request_json = serde_json::to_string(&request)?;
        if self.wire_dump {
            self.output.lines("> ", &serde_json::to_string_pretty(&request)?)?;
        }
        self.write_payload(&request_json)
    }

    fn wait_for_response<T>(&mut self, request_id: RequestId, method: &str) -> Result<T>
    where
        T: DeserializeOwned,
    {
        loop {
            let (message, wire_bytes) = self.read_jsonrpc_message(/*allow_prompt*/ false)?;

            match message {
                JSONRPCMessage::Response(JSONRPCResponse { id, result }) => {
                    if id == request_id {
                        return serde_json::from_value(result)
                            .with_context(|| format!("{method} response missing payload"));
                    }
                }
                JSONRPCMessage::Error(err) => {
                    if err.id == request_id {
                        bail!("{method} failed: {err:?}");
                    }
                }
                JSONRPCMessage::Notification(notification) => {
                    self.observe_prompt_lifecycle(&notification)?;
                    if self.pending_notifications.len() >= MAX_PENDING_NOTIFICATIONS {
                        bail!(
                            "{method}: pending notification limit of {MAX_PENDING_NOTIFICATIONS} messages exceeded"
                        );
                    }
                    if wire_bytes
                        > MAX_PENDING_NOTIFICATION_WIRE_BYTES - self.pending_notification_wire_bytes
                    {
                        bail!(
                            "{method}: pending notification limit of {MAX_PENDING_NOTIFICATION_WIRE_BYTES} wire bytes exceeded"
                        );
                    }
                    self.pending_notifications
                        .push_back((notification, wire_bytes));
                    self.pending_notification_wire_bytes += wire_bytes;
                }
                JSONRPCMessage::Request(request) => {
                    self.handle_server_request(request, wire_bytes)?;
                }
            }
        }
    }

    fn next_notification(&mut self) -> Result<JSONRPCNotification> {
        self.check_operation_deadline()?;
        if let Some((notification, wire_bytes)) = self.pending_notifications.pop_front() {
            self.pending_notification_wire_bytes -= wire_bytes;
            return Ok(notification);
        }

        loop {
            let (message, wire_bytes) = self.read_jsonrpc_message(/*allow_prompt*/ true)?;

            match message {
                JSONRPCMessage::Notification(notification) => {
                    self.observe_prompt_lifecycle(&notification)?;
                    return Ok(notification);
                }
                JSONRPCMessage::Response(_) | JSONRPCMessage::Error(_) => {
                    // No outstanding requests, so ignore stray responses/errors for now.
                    continue;
                }
                JSONRPCMessage::Request(request) => {
                    self.handle_server_request(request, wire_bytes)?;
                }
            }
        }
    }

    fn read_jsonrpc_message(&mut self, allow_prompt: bool) -> Result<(JSONRPCMessage, usize)> {
        loop {
            if allow_prompt {
                self.advance_terminal_prompt()?;
            }
            let poll = allow_prompt
                && self.active_prompt.as_ref().is_some_and(|active| {
                    !active.retired || !self.pending_prompts.is_empty()
                });
            let Some(raw) = self.read_payload(poll)? else {
                continue;
            };
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }

            let parsed: Value =
                serde_json::from_str(trimmed).context("response was not valid JSON-RPC")?;
            if self.wire_dump {
                self.output.lines("< ", &serde_json::to_string_pretty(&parsed)?)?;
            }
            let message: JSONRPCMessage = serde_json::from_value(parsed)
                .context("response was not a valid JSON-RPC message")?;
            return Ok((message, trimmed.len()));
        }
    }

    fn service_lease_connection(&self, duration: Duration) -> Result<()> {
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

    fn request_id(&self) -> RequestId {
        RequestId::String(Uuid::new_v4().to_string())
    }

    fn handle_server_request(&mut self, request: JSONRPCRequest, wire_bytes: usize) -> Result<()> {
        // An observer must not settle another client's request, even with an
        // error or decline. Do this before parsing typed request parameters.
        if self.observe_only {
            return self.output.line(format_args!(
                "< observing server request {}; not sending a response",
                request.method
            ));
        }
        let request_id = request.id.clone();
        let method = request.method.clone();
        let server_request = match ServerRequest::try_from(request) {
            Ok(request) => request,
            Err(_) if ServerRequest::is_known_method(&method) => {
                return self.reject_server_request(request_id, -32602, "invalid server request parameters");
            }
            Err(_) => {
                return self.reject_server_request(request_id, -32601, "unsupported server request method");
            }
        };

        match server_request {
            ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
                self.handle_command_execution_request_approval(request_id, params)
            }
            ServerRequest::FileChangeRequestApproval { request_id, params } => {
                self.decline_file_change_request(request_id, params)
            }
            ServerRequest::ToolRequestUserInput { request_id, params } => {
                if self.noninteractive {
                    return self.reject_server_request(
                        request_id, -32600, "finite commands do not accept terminal user input",
                    );
                }
                if self.active_prompt.as_ref().is_some_and(|active| active.request_id == request_id)
                    || self.pending_prompts.iter().any(|pending| pending.request_id == request_id)
                {
                    return Ok(());
                }
                if self.pending_prompts.len() >= MAX_PENDING_NOTIFICATIONS
                    || wire_bytes > MAX_PENDING_NOTIFICATION_WIRE_BYTES - self.pending_prompt_wire_bytes
                {
                    return self.reject_server_request(request_id, -32000, "terminal question queue full");
                }
                // RPC deadlines apply even in interactive mode. Defer the
                // terminal read until the RPC and older notifications settle.
                self.pending_prompt_wire_bytes += wire_bytes;
                self.pending_prompts.push_back(PendingTerminalPrompt { request_id, params, wire_bytes });
                Ok(())
            }
            ServerRequest::DynamicToolCall { request_id, .. } => {
                self.send_server_request_response(
                    request_id,
                    &DynamicToolCallResponse {
                        success: false,
                        content_items: vec![DynamicToolCallOutputContentItem::InputText {
                            text: "This client only registers dynamic tools; the tool was not executed.".to_string(),
                        }],
                    },
                )
            }
            ServerRequest::McpServerElicitationRequest { request_id, .. } => {
                self.send_server_request_response(
                    request_id,
                    &McpServerElicitationRequestResponse {
                        action: McpServerElicitationAction::Decline,
                        content: None,
                        meta: None,
                    },
                )
            }
            _ => self.reject_server_request(request_id, -32601, "unsupported server request method"),
        }
    }

    fn reject_server_request(&mut self, id: RequestId, code: i64, message: &str) -> Result<()> {
        self.write_jsonrpc_message(JSONRPCMessage::Error(JSONRPCError {
            id,
            error: JSONRPCErrorError { code, data: None, message: message.to_string() },
        }))
    }

    fn advance_terminal_prompt(&mut self) -> Result<()> {
        if let Some(active) = self.active_prompt.as_ref() {
            let Some(response) = active.prompt.poll() else {
                return Ok(());
            };
            let Some(active) = self.active_prompt.take() else {
                return Ok(());
            };
            self.pending_prompt_wire_bytes -= active.wire_bytes;
            if !active.retired {
                match response {
                    Ok(response) => self.send_server_request_response(active.request_id, &response)?,
                    Err(error)
                        if error.downcast_ref::<std::io::Error>().is_some_and(|error| {
                            error.kind() == std::io::ErrorKind::Interrupted
                        }) =>
                    {
                        return Err(error);
                    }
                    Err(error) => self.reject_server_request(active.request_id, -32600, &error.to_string())?,
                }
            }
        }
        while let Some(PendingTerminalPrompt { request_id, params, wire_bytes }) = self.pending_prompts.pop_front() {
            let thread_id = params.thread_id.clone();
            let turn_id = params.turn_id.clone();
            match request_user_input::Prompt::start(params) {
                Ok(prompt) => {
                    self.active_prompt = Some(ActiveTerminalPrompt {
                        request_id, thread_id, turn_id, wire_bytes, prompt, retired: false,
                    });
                    break;
                }
                Err(error) => {
                    self.pending_prompt_wire_bytes -= wire_bytes;
                    self.reject_server_request(request_id, -32600, &error.to_string())?;
                }
            }
        }
        Ok(())
    }

    fn observe_prompt_lifecycle(&mut self, notification: &JSONRPCNotification) -> Result<()> {
        if self.active_prompt.is_none() && self.pending_prompts.is_empty() {
            return Ok(());
        }
        // Inspect only lifecycle identities; do not clone an entire turn/item payload.
        let Some(params) = notification.params.as_ref() else { return Ok(()) };
        let thread_id = params.get("threadId").and_then(Value::as_str);
        let request_id: Option<RequestId> = match notification.method.as_str() {
            "serverRequest/resolved" => params.get("requestId").cloned()
                .and_then(|value| serde_json::from_value(value).ok()),
            "turn/completed" | "thread/closed" => None,
            _ => return Ok(()),
        };
        let turn_id = params.pointer("/turn/id").and_then(Value::as_str);
        let retired = |id: &RequestId, thread: &str, turn: &str| {
            thread_id == Some(thread) && match notification.method.as_str() {
                "serverRequest/resolved" => request_id.as_ref() == Some(id),
                "turn/completed" => turn_id == Some(turn),
                "thread/closed" => true,
                _ => false,
            }
        };

        let mut retired_wire_bytes = 0;
        self.pending_prompts.retain(|pending| {
            let retired = retired(&pending.request_id, &pending.params.thread_id, &pending.params.turn_id);
            if retired {
                retired_wire_bytes += pending.wire_bytes;
            }
            !retired
        });
        self.pending_prompt_wire_bytes -= retired_wire_bytes;
        if let Some(active) = self.active_prompt.as_mut()
            && !active.retired
            && retired(&active.request_id, &active.thread_id, &active.turn_id)
        {
            active.retired = true;
            active.prompt.cancel();
            self.output.line(format_args!("\n[terminal question closed; any pending input will be discarded]"))?;
        }
        Ok(())
    }

    fn handle_command_execution_request_approval(
        &mut self,
        request_id: RequestId,
        params: CommandExecutionRequestApprovalParams,
    ) -> Result<()> {
        let CommandExecutionRequestApprovalParams {
            thread_id,
            turn_id,
            item_id,
            started_at_ms: _,
            approval_id,
            environment_id,
            reason,
            network_approval_context,
            command,
            cwd,
            command_actions,
            additional_permissions,
            proposed_execpolicy_amendment,
            proposed_network_policy_amendments,
            available_decisions,
        } = params;

        self.output.line(format_args!(
            "\n< commandExecution approval requested for thread {thread_id}, turn {turn_id}, item {item_id}, approval {}",
            approval_id.as_deref().unwrap_or("<none>")
        ))?;
        self.command_approval_count += 1;
        if let Some(environment_id) = environment_id.as_deref() {
            self.output.line(format_args!("< environment: {environment_id}"))?;
        }
        if let Some(reason) = reason.as_deref() {
            self.output.line(format_args!("< reason: {reason}"))?;
        }
        if let Some(network_approval_context) = network_approval_context.as_ref() {
            self.output.line(format_args!("< network approval context: {network_approval_context:?}"))?;
        }
        if let Some(available_decisions) = available_decisions.as_ref() {
            self.output.line(format_args!("< available decisions: {available_decisions:?}"))?;
        }
        if let Some(command) = command.as_deref() {
            self.output.line(format_args!("< command: {command}"))?;
        }
        if let Some(cwd) = cwd.as_ref() {
            self.output.line(format_args!("< cwd: {cwd}"))?;
        }
        if let Some(command_actions) = command_actions.as_ref()
            && !command_actions.is_empty()
        {
            self.output.line(format_args!("< command actions: {command_actions:?}"))?;
        }
        if let Some(additional_permissions) = additional_permissions.as_ref() {
            self.output.line(format_args!("< additional permissions: {additional_permissions:?}"))?;
        }
        if let Some(execpolicy_amendment) = proposed_execpolicy_amendment.as_ref() {
            self.output.line(format_args!("< proposed execpolicy amendment: {execpolicy_amendment:?}"))?;
        }
        if let Some(network_policy_amendments) = proposed_network_policy_amendments.as_ref() {
            self.output.line(format_args!("< proposed network policy amendments: {network_policy_amendments:?}"))?;
        }

        let Some(decision) = test_client_command_approval(available_decisions.as_deref()) else {
            // A JSON-RPC error would settle the shared approval as a denial.
            // With no offered denial, leave another eligible client to decide.
            return self.output.line(format_args!(
                "< commandExecution request for item {item_id} offers no denial; left unanswered"
            ));
        };
        let response = CommandExecutionRequestApprovalResponse {
            decision: decision.clone(),
        };
        self.send_server_request_response(request_id, &response)?;
        self.output.line(format_args!(
            "< commandExecution decision for approval #{} on item {item_id}: {:?}",
            self.command_approval_count, decision
        ))?;
        Ok(())
    }

    fn decline_file_change_request(
        &mut self,
        request_id: RequestId,
        params: FileChangeRequestApprovalParams,
    ) -> Result<()> {
        let FileChangeRequestApprovalParams {
            thread_id,
            turn_id,
            item_id,
            started_at_ms: _,
            reason,
            grant_root,
        } = params;

        self.output.line(format_args!(
            "\n< fileChange approval requested for thread {thread_id}, turn {turn_id}, item {item_id}"
        ))?;
        if let Some(reason) = reason.as_deref() {
            self.output.line(format_args!("< reason: {reason}"))?;
        }
        if let Some(grant_root) = grant_root.as_deref() {
            self.output.line(format_args!("< grant root: {}", grant_root.display()))?;
        }

        let response = FileChangeRequestApprovalResponse {
            decision: FileChangeApprovalDecision::Decline,
        };
        self.send_server_request_response(request_id, &response)?;
        self.output.line(format_args!("< declined fileChange request for item {item_id}"))?;
        Ok(())
    }

    fn send_server_request_response<T>(&mut self, request_id: RequestId, response: &T) -> Result<()>
    where
        T: Serialize,
    {
        let message = JSONRPCMessage::Response(JSONRPCResponse {
            id: request_id,
            result: serde_json::to_value(response)?,
        });
        self.write_jsonrpc_message(message)
    }

    fn write_jsonrpc_message(&mut self, message: JSONRPCMessage) -> Result<()> {
        let payload = serde_json::to_string(&message)?;
        if let Some(pretty) = wire_diagnostic(&message, self.wire_dump)? {
            self.output.lines("> ", &pretty)?;
        }
        self.write_payload(&payload)
    }

    fn write_payload(&mut self, payload: &str) -> Result<()> {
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

    fn read_payload(&mut self, poll: bool) -> Result<Option<String>> {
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


// Answer contents never belong in diagnostics, even with explicit wire logging.
fn wire_diagnostic(message: &JSONRPCMessage, enabled: bool) -> Result<Option<String>> {
    if !enabled {
        return Ok(None);
    }
    if let JSONRPCMessage::Response(response) = message
        && response.result.get("answers").is_some()
    {
        return Ok(Some(format!(
            "response {:?}: [user input answers redacted]",
            response.id
        )));
    }
    Ok(Some(serde_json::to_string_pretty(message)?))
}

fn test_client_command_approval(
    offered: Option<&[CommandExecutionApprovalDecision]>,
) -> Option<CommandExecutionApprovalDecision> {
    use CommandExecutionApprovalDecision::{Cancel, Decline};

    match offered {
        None => Some(Decline),
        Some(offered) if offered.contains(&Decline) => Some(Decline),
        Some(offered) if offered.contains(&Cancel) => Some(Cancel),
        Some(_) => None,
    }
}

#[cfg(test)]
mod approval_tests {
    use super::CommandExecutionApprovalDecision::{Accept, AcceptForSession, Cancel, Decline};
    use super::test_client_command_approval;

    #[test]
    fn contract_audit_command_approval_resolves_only_to_an_offered_denial() {
        assert_eq!(test_client_command_approval(None), Some(Decline));
        assert_eq!(test_client_command_approval(Some(&[Accept, Decline])), Some(Decline));
        assert_eq!(test_client_command_approval(Some(&[Cancel])), Some(Cancel));
        assert_eq!(test_client_command_approval(Some(&[Accept, AcceptForSession])), None);
        assert_eq!(test_client_command_approval(Some(&[])), None);
    }
}

struct TestClientTracing {
    otel_provider: Option<OtelProvider>,
    traces_enabled: bool,
}

impl TestClientTracing {
    async fn initialize(config_overrides: &[String]) -> Result<Self> {
        let cli_kv_overrides = CliConfigOverrides {
            raw_overrides: config_overrides.to_vec(),
        }
        .parse_overrides()
        .map_err(|e| anyhow::anyhow!("error parsing -c overrides: {e}"))?;
        let config = Config::load_with_cli_overrides(cli_kv_overrides)
            .await
            .context("error loading config")?;
        let otel_provider = codex_core::otel_init::build_provider_async(
            &config,
            env!("CARGO_PKG_VERSION"),
            Some(OTEL_SERVICE_NAME),
            DEFAULT_ANALYTICS_ENABLED,
        )
        .await
        .map_err(|e| anyhow::anyhow!("error loading otel config: {e}"))?;
        let traces_enabled = otel_provider
            .as_ref()
            .and_then(|provider| provider.tracer_provider.as_ref())
            .is_some();
        if let Some(provider) = otel_provider.as_ref()
            && traces_enabled
        {
            let _ = tracing_subscriber::registry()
                .with(provider.tracing_layer())
                .try_init();
        }
        Ok(Self {
            traces_enabled,
            otel_provider,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TraceSummary {
    Enabled { url: String },
    Disabled,
}

impl TraceSummary {
    fn capture(traces_enabled: bool) -> Self {
        if !traces_enabled {
            return Self::Disabled;
        }
        current_span_w3c_trace_context()
            .as_ref()
            .and_then(trace_url_from_context)
            .map_or(Self::Disabled, |url| Self::Enabled { url })
    }
}

fn trace_url_from_context(trace: &W3cTraceContext) -> Option<String> {
    let traceparent = trace.traceparent.as_deref()?;
    let mut parts = traceparent.split('-');
    match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(_version), Some(trace_id), Some(_span_id), Some(_trace_flags))
            if trace_id.len() == 32 =>
        {
            Some(format!("go/trace/{trace_id}"))
        }
        _ => None,
    }
}

fn print_trace_summary(output: &CommandOutput, trace_summary: &TraceSummary) -> Result<()> {
    match trace_summary {
        TraceSummary::Enabled { url } => output.write(format_args!("\n[Datadog trace]\n{url}\n\n")),
        TraceSummary::Disabled => output.write(format_args!("\n[Datadog trace]\n{TRACE_DISABLED_MESSAGE}\n\n")),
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
            tracing::warn!(%error, "owned app-server cleanup not confirmed");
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


