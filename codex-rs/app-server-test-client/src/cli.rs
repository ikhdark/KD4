//! Owns the command line of the test client.

use std::path::PathBuf;

use clap::ArgAction;
use clap::Parser;
use clap::Subcommand;

/// Minimal launcher that initializes the Codex app-server and logs the handshake.
#[derive(Parser)]
#[command(
    author = "Codex",
    version,
    about = "Bootstrap Codex app-server",
    long_about = "Bootstrap Codex app-server. Use --command-timeout-seconds 600 to bound setup, connection, and execution (including turn completion); transport and telemetry cleanup are separate. Terminal user-input requests are rejected in this mode. The test client never grants command or file-change approvals. On timeout, a remote turn may still be running: inspect its state rather than automatically resubmitting. Watch and login retain intentional unbounded waits. Set CODEX_APP_SERVER_TEST_CLIENT_WIRE_DUMP to enable full wire diagnostics (user input answers are redacted)."
)]
pub(super) struct Cli {
    /// Path to the `codex` CLI binary. When set, requests use stdio by
    /// spawning `codex app-server` as a child process.
    #[arg(long, env = "CODEX_BIN", global = true)]
    pub(crate) codex_bin: Option<PathBuf>,

    /// Existing websocket server URL to connect to.
    ///
    /// If neither `--codex-bin` nor `--url` is provided, defaults to
    /// `ws://127.0.0.1:4222`.
    #[arg(long, env = "CODEX_APP_SERVER_URL", global = true)]
    pub(crate) url: Option<String>,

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
    pub(crate) config_overrides: Vec<String>,

    /// JSON array of dynamic tool specs or a single tool object.
    /// Registration only: this client cannot execute dynamic tool calls.
    /// Prefix a filename with '@' to read from a file.
    ///
    /// Example:
    ///   --dynamic-tools '[{"type":"function","name":"demo","description":"Demo","inputSchema":{"type":"object"}}]'
    ///   --dynamic-tools @/path/to/tools.json
    #[arg(long, value_name = "json-or-@file", global = true)]
    pub(crate) dynamic_tools: Option<String>,

    /// Bound setup, connection, and execution (including turn completion).
    /// Transport and telemetry cleanup share an additional allowance of up to 250 ms.
    /// This noninteractive mode rejects
    /// terminal input; watch and login remain unbounded.
    #[arg(long, value_name = "seconds", value_parser = clap::value_parser!(u64).range(1..), global = true)]
    pub(crate) command_timeout_seconds: Option<u64>,

    #[command(subcommand)]
    pub(crate) command: CliCommand,
}

#[derive(Subcommand)]
pub(super) enum CliCommand {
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
