//! `codex debug run-turn`: one real turn, offline, with a scripted or recorded model.
//!
//! The command supervises a child copy of itself. The child gets an isolated home
//! and no provider settings, and the supervisor can end it when its loop hangs.

mod counterfactual;
mod document;
mod normalize;
mod recording;
mod scripted;
mod session;
mod source;
mod tool_side;
mod workers;

use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::Context;
use clap::Parser;
use codex_protocol::protocol::ReplayDisposition;
use codex_utils_cli::CliConfigOverrides;
use serde_json::json;

use crate::write_stdout_with;
use document::EndState;

/// Replaced by the supervisor, never inherited.
const HOME_ENV: &str = "CODEX_HOME";
/// The one setting the child keeps: where the user put the Code Mode program.
const CODE_MODE_HOST_ENV: &str = "CODEX_CODE_MODE_HOST_PATH";
/// Environment settings that could point the child at a real home, account or endpoint.
const PROVIDER_ENV_PREFIXES: [&str; 3] = ["CODEX_", "KD4_", "OPENAI_"];
/// Lets the child print what it has before the supervisor ends it.
const CHILD_EXIT_GRACE: Duration = Duration::from_secs(20);
/// The document was printed, but its turn did not complete. A failure to run at all exits with 1.
const UNFINISHED_EXIT_CODE: i32 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum ToolSource {
    /// Run the real tools in the workspace.
    Real,
    /// Answer tool calls from the recording. Only plan updates are applied for real.
    Recorded,
}

#[derive(Debug, Parser)]
pub(crate) struct DebugRunTurnCommand {
    /// A script (.json) or a recorded rollout (.jsonl).
    ///
    /// Optional script fields include reasoning_effort and the catalog model_messages object.
    /// Script: {"prompt": "...", "responses": [[item, ...], ...]}, one entry per model
    /// request. An item is {"exec": "<Code Mode source>"}, {"wait": {}} for the cell that is
    /// still running, {"answer": "<final text>"}, {"say": "<progress text>"} or a raw
    /// Responses output item. An entry can also be
    /// {"items": [...], "usage": {"input_tokens": 1, "output_tokens": 1}, "delay_ms": 500}.
    /// "select_effort": "low" beside "items" is the user who changes the effort while the model
    /// works on that reply. changed_bytes in /requests/items names what the next request did not
    /// send again byte for byte. "takes_effort_updates": false stands for a model without them.
    /// "workers": {"<task_name>": [[item, ...], ...]} answers the workers that the turn starts.
    /// {{<call ID>#<JSON pointer>}} inserts a value from an earlier JSON result of the same
    /// thread. Calls are call_<entry>_<item>, and call_<task_name>_<entry>_<item> in a worker.
    ///
    /// A reply that does not complete is {"items": [...], "close": 1012}, which closes the
    /// connection with that code, {"items": [...], "close": "drop"}, which loses it, or
    /// {"items": [...], "error": {"status": 503, "error": {"code": "server_is_overloaded"}}},
    /// which sends this error event, with optional "headers". Without items it ends before the
    /// response starts. Add an entry for each request that recovery should send. See
    /// /interruptions, /end/replay_disposition and reply_end in /requests/items.
    #[arg(value_name = "SOURCE")]
    source: PathBuf,

    /// Existing folder the turn works in. Calls that name files outside it are refused.
    /// A program to run may be installed anywhere.
    #[arg(long, value_name = "DIR")]
    workspace: PathBuf,

    /// Turn to replay from a recording. Optional when it holds one turn.
    #[arg(long, value_name = "TURN_ID")]
    turn: Option<String>,

    /// Default: real for a script, recorded for a recording.
    #[arg(long, value_enum)]
    tools: Option<ToolSource>,

    /// In a recorded replay, refuse this function or custom tool call instead of returning
    /// its result and applying its plan updates. See /recording/counterfactual and
    /// /recording/first_difference. This does not predict the model's next action.
    #[arg(long, value_name = "CALL_ID")]
    refuse_call: Option<String>,

    /// End the run after this many seconds.
    #[arg(long, value_name = "SECONDS", default_value_t = 120, value_parser = clap::value_parser!(u64).range(1..=3600))]
    time_limit: u64,

    /// Keep the isolated home, with the new rollout, in this new or empty folder.
    #[arg(long, value_name = "DIR")]
    home: Option<PathBuf>,

    /// Set by the supervisor for its child, which runs the turn in this home.
    #[arg(long, value_name = "DIR", hide = true, conflicts_with = "home")]
    child_home: Option<PathBuf>,
}

pub(crate) async fn run_debug_run_turn_command(
    command: DebugRunTurnCommand,
    config_overrides: CliConfigOverrides,
) -> anyhow::Result<()> {
    match command.child_home.clone() {
        Some(home) => {
            // A direct --child-home invocation must not redirect journals into a real home.
            anyhow::ensure!(
                home.is_absolute()
                    && std::env::var_os(HOME_ENV).as_deref() == Some(home.as_os_str())
                    && inherited_provider_settings().next().is_none()
                    && std::fs::read_dir(&home)?.next().is_none(),
                "the offline turn needs an unused home: {}",
                home.display()
            );
            // Before anything could resolve a route.
            codex_http_client::deny_network_for_process();
            let end = session::run(command, home, config_overrides).await?;
            exit_for(end)
        }
        None => supervise(command, config_overrides).await,
    }
}

/// The document says what happened. The exit code only separates a finished turn from the rest.
fn exit_for(end: EndState) -> anyhow::Result<()> {
    if end.finished() { Ok(()) } else { std::process::exit(UNFINISHED_EXIT_CODE) }
}

fn inherited_provider_settings() -> impl Iterator<Item = OsString> {
    std::env::vars_os().filter_map(|(name, _)| {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        (upper != CODE_MODE_HOST_ENV
            && upper != HOME_ENV
            && PROVIDER_ENV_PREFIXES.iter().any(|prefix| upper.starts_with(prefix)))
        .then_some(name)
    })
}

async fn supervise(
    command: DebugRunTurnCommand,
    config_overrides: CliConfigOverrides,
) -> anyhow::Result<()> {
    let home = IsolatedHome::create(command.home.as_deref())?;
    let time_limit = Duration::from_secs(command.time_limit);
    let mut child = tokio::process::Command::new(std::env::current_exe()?);
    for name in inherited_provider_settings() {
        child.env_remove(name);
    }
    child
        .env(HOME_ENV, home.path())
        .args(config_overrides.raw_overrides.iter().flat_map(|value| ["-c", value.as_str()]))
        .args(["debug", "run-turn"])
        .arg(&command.source)
        .arg("--workspace")
        .arg(&command.workspace)
        .arg("--child-home")
        .arg(home.path())
        .args(["--time-limit", &command.time_limit.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true);
    if let Some(turn) = &command.turn {
        child.arg("--turn").arg(turn);
    }
    if let Some(call_id) = &command.refuse_call {
        child.arg("--refuse-call").arg(call_id);
    }
    if let Some(tools) = command.tools {
        child.args(["--tools", match tools {
            ToolSource::Real => "real",
            ToolSource::Recorded => "recorded",
        }]);
    }
    let output = child.spawn().context("could not start the isolated run")?.wait_with_output();
    let output = match tokio::time::timeout(time_limit + CHILD_EXIT_GRACE, output).await {
        Ok(output) => output?,
        // Dropping the wait ends the child. Its own limit did not work, so nothing is known.
        Err(_) => {
            let document = document::unavailable(EndState::TimedOut, "the run did not stop at its time limit and was ended");
            print_document(&document)?;
            drop(home);
            return exit_for(EndState::TimedOut);
        }
    };
    write_stdout_with(|stdout| std::io::Write::write_all(stdout, &output.stdout))?;
    drop(home);
    if output.status.code() == Some(UNFINISHED_EXIT_CODE) {
        std::process::exit(UNFINISHED_EXIT_CODE);
    }
    anyhow::ensure!(output.status.success(), "the offline turn could not run; see the message above");
    Ok(())
}

fn print_document(document: &serde_json::Value) -> anyhow::Result<()> {
    write_stdout_with(|stdout| {
        serde_json::to_writer_pretty(&mut *stdout, document)?;
        std::io::Write::write_all(stdout, b"\n")
    })?;
    Ok(())
}

/// The child's whole KD4 state. Never an existing home.
enum IsolatedHome {
    Kept(PathBuf),
    Temporary(PathBuf),
}

impl IsolatedHome {
    fn create(requested: Option<&Path>) -> anyhow::Result<Self> {
        let Some(requested) = requested else {
            let path = std::env::temp_dir().join(format!("kd4-offline-turn-{}", std::process::id()));
            std::fs::create_dir(&path)
                .with_context(|| format!("could not create {}", path.display()))?;
            return Ok(Self::Temporary(dunce::canonicalize(path)?));
        };
        std::fs::create_dir_all(requested)?;
        anyhow::ensure!(
            std::fs::read_dir(requested)?.next().is_none(),
            "--home must be a new or empty folder: {}",
            requested.display()
        );
        Ok(Self::Kept(dunce::canonicalize(requested)?))
    }

    fn path(&self) -> &Path {
        match self {
            Self::Kept(path) | Self::Temporary(path) => path,
        }
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        if let Self::Temporary(path) = self
            && let Err(error) = std::fs::remove_dir_all(&*path)
        {
            eprintln!("could not remove {}: {error}", path.display());
        }
    }
}

/// Shape shared by every document, so that a pointer resolves even in a failed run.
const DOCUMENT_SCHEMA: &str = "kd4_offline_turn_v1";

/// A missing replay disposition means that the turn reported none, not that sending again is safe.
fn end_value(
    end: EndState,
    detail: Option<String>,
    replay_disposition: Option<ReplayDisposition>,
) -> serde_json::Value {
    json!({
        "state": end.as_str(),
        "finished": end.finished(),
        "detail": detail,
        "replay_disposition": replay_disposition,
    })
}
