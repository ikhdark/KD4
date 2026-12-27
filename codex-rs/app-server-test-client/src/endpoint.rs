//! Owns which app-server a command connects to.

use std::path::PathBuf;
use std::time::Instant;

use anyhow::Result;
use anyhow::bail;

use super::cli::Cli;
use super::cli::CliCommand;
use super::finite_command::FiniteCommand;

pub(super) enum Target {
    SpawnCodex(PathBuf),
    ConnectWs(String),
}

pub(super) struct Endpoint {
    pub(super) target: Target,
    pub(super) budget: Option<FiniteCommand>,
}

impl Endpoint {
    pub(super) fn websocket(url: &str) -> Self {
        Self { target: Target::ConnectWs(url.to_string()), budget: None }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.budget.as_ref().map(|budget| budget.deadline)
    }
}

pub(super) fn validate_endpoint_options(cli: &Cli) -> Result<()> {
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
    if matches!(endpoint, Target::ConnectWs(_)) && !cli.config_overrides.is_empty() {
        bail!(
            "--config only configures a spawned app-server; use --codex-bin or configure the existing websocket server instead"
        );
    }
    Ok(())
}

pub(super) fn resolve_endpoint(codex_bin: Option<PathBuf>, url: Option<String>) -> Result<Target> {
    if codex_bin.is_some() && url.is_some() {
        bail!("--codex-bin and --url are mutually exclusive");
    }
    if let Some(codex_bin) = codex_bin {
        return Ok(Target::SpawnCodex(codex_bin));
    }
    if let Some(url) = url {
        return Ok(Target::ConnectWs(url));
    }
    Ok(Target::ConnectWs("ws://127.0.0.1:4222".to_string()))
}

pub(super) fn resolve_shared_websocket_url(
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
