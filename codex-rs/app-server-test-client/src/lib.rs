//! Running one command, with or without an observing deadline.

use std::thread;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use clap::Parser;

mod cli;
mod client;
mod commands;
mod endpoint;
mod finite_command;
mod native_io;
mod process;
mod request_user_input;
mod websocket;

use commands::run_command;
use cli::Cli;
use cli::CliCommand;
use endpoint::Endpoint;
use endpoint::resolve_endpoint;
use endpoint::resolve_shared_websocket_url;
use endpoint::validate_endpoint_options;
use finite_command::FINITE_CLEANUP_TIMEOUT;
use finite_command::FiniteCommand;
use finite_command::command_deadline;
use finite_command::until;

// Preserve the original tracing target for command and client instrumentation.
const TRACE_TARGET: &str = module_path!();

const PROMPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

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
