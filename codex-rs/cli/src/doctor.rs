//! Implements the `codex doctor` diagnostic report.
//!
//! Doctor is intentionally read-mostly: checks inspect the current installation,
//! configuration, authentication, terminal, state paths, and bounded reachability
//! probes without attempting repair or starting long-lived services. Each check
//! returns a redacted, serializable row so the same data can back the human
//! summary and `--json` support report.
//!
//! A failing check should describe the problem and remediation, but it should not
//! mutate user state. That keeps the command safe to run before filing a support
//! issue or while diagnosing a broken local installation.

use std::env;
use std::io::IsTerminal;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use crate::RootOptions;
use clap::Parser;
use codex_arg0::Arg0DispatchPaths;
use codex_core::config::Config;
use codex_core::config::find_codex_home_async;
use codex_login::AuthManager;
use codex_http_client::HttpClientFactory;
use codex_login::load_auth_dot_json;
use codex_utils_cli::CliConfigOverrides;
use supports_color::Stream;

mod auth;
mod check_execution;
mod companion_binaries;
mod config;
mod config_load;
mod desktop;
mod git;
mod installation;
mod json;
mod local_publish;
mod mcp;
mod network;
mod output;
mod probe_command;
mod progress;
mod redaction;
mod report;
mod runtime;
mod state;
mod system;
mod terminal;
mod thread_inventory;
mod title;
mod updates;

use auth::auth_check;
use config::config_check;
use config::sandbox_check;
use git::git_check;
use installation::installation_check;
use json::redacted_json_report;
use mcp::mcp_check;
use network::network_check;
use network::provider_reachability_check;
use network::websocket_reachability_check;
use output::HumanOutputOptions;
use output::render_human_report;
use progress::doctor_progress;
use runtime::runtime_check;
use crate::doctor::companion_binaries::search_check;
use state::fallback_state_check;
use state::state_check;
use system::system_check;
use terminal::terminal_check;
use thread_inventory::thread_inventory_check;
use title::terminal_title_check;
use updates::updates_check;
use check_execution::run_async_check;
use check_execution::run_sync_check;
use config_load::load_config;
use report::CheckHighlight;
use report::DoctorCheck;
use report::DoctorIssue;
use report::DoctorReport;
use report::generated_at;
use report::overall_status;

const LOCALE_ENV_VARS: &[&str] = &["LC_ALL", "LC_CTYPE", "LANG"];

/// Options for building a local Codex diagnostic report.
///
/// By default the command runs the full bounded diagnostic set. Human output includes
/// detailed diagnostics by default; --summary keeps the terminal output compact.
#[derive(Debug, Parser)]
pub struct DoctorCommand {
    /// Emit a redacted machine-readable report.
    #[arg(long, default_value_t = false)]
    json: bool,

    /// Only verify runtime provenance and the local Desktop runtime, without loading config or probing services.
    #[arg(long, default_value_t = false)]
    runtime_only: bool,

    /// Only show grouped check rows and the final count summary.
    #[arg(long, default_value_t = false)]
    summary: bool,

    /// Expand long lists in detailed human output.
    #[arg(long, default_value_t = false)]
    all: bool,

    /// Disable ANSI color in human output.
    #[arg(long, default_value_t = false)]
    no_color: bool,

    /// Use ASCII status labels and separators in human output.
    #[arg(long, default_value_t = false)]
    ascii: bool,
}

use codex_protocol::doctor::CheckStatus;

/// Builds, renders, and exits according to the current doctor report.
///
/// This is the CLI entry point for codex doctor. It does not repair issues;
/// failures are represented in the report and cause a non-zero process exit so
/// scripts can distinguish a clean environment from one that needs attention.
pub async fn run_doctor(
    command: DoctorCommand,
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        !command.runtime_only || interactive.cwd.is_none(),
        "`--cd` is not supported for `codex doctor --runtime-only`"
    );
    let report = build_report(&command, root_config_overrides, interactive, arg0_paths).await;

    if command.json {
        out_println!(
            "{}",
            serde_json::to_string_pretty(&redacted_json_report(&report))?
        )?;
    } else {
        out_print!(
            "{}",
            render_human_report(&report, human_output_options(&command))
        )?;
    }

    if report.overall_status == CheckStatus::Fail {
        std::process::exit(1);
    }

    Ok(())
}

#[expect(
    clippy::expect_used,
    reason = "A failed diagnostic worker cannot provide authoritative health checks or a reachability plan"
)]
async fn build_report(
    command: &DoctorCommand,
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
) -> DoctorReport {
    let progress = doctor_progress(command.json);
    let mut checks = Vec::new();
    if !command.runtime_only {
        checks.push(run_sync_check("system", progress.clone(), system_check));
        checks.push(run_sync_check("installation", progress.clone(), || {
            installation_check(!command.summary)
        }));
    }
    checks.push(run_sync_check("runtime", progress.clone(), runtime_check));
    if let Some(local_target) = runtime::local_publish_target_path() {
        let expected_codex_home = find_codex_home_async()
            .await
            .ok()
            .map(codex_utils_absolute_path::AbsolutePathBuf::into_path_buf);
        // Both checks verify the same payload; the publish script polls this report while
        // Desktop restarts, so hash it once and let the independent probes overlap.
        let target_sha256 = runtime::target_sha256(&local_target).await;
        let (local_publish_check, desktop_check) = tokio::join!(
            run_async_check(
                "local publish",
                progress.clone(),
                runtime::local_publish_check(local_target.clone(), target_sha256.clone()),
            ),
            run_async_check(
                "desktop",
                progress.clone(),
                desktop::desktop_runtime_chain_check(
                    local_target,
                    target_sha256,
                    expected_codex_home,
                    !command.summary,
                ),
            ),
        );
        checks.extend([local_publish_check, desktop_check]);
    }
    if command.runtime_only {
        progress.settle();
        return DoctorReport {
            schema_version: 1,
            generated_at: generated_at(),
            overall_status: overall_status(&checks),
            codex_version: codex_utils_build_info::CODEX_VERSION.to_string(),
            checks,
        };
    }
    checks.push(run_sync_check("code mode", progress.clone(), runtime::code_mode_check));
    checks.push(run_async_check("search", progress.clone(), search_check()).await);

    progress.begin("config");
    let config_result = load_config(root_config_overrides, interactive, arg0_paths).await;
    match &config_result {
        Ok(config) => {
            let auth_manager =
                AuthManager::shared_from_config(config).await;
            let blocking_config = config.clone();
            let blocking_progress = progress.clone();
            let no_color = command.no_color;
            let blocking_checks = tokio::task::spawn_blocking(move || {
                let config = &blocking_config;
                let progress = blocking_progress;
                let stored_auth = load_auth_dot_json(&config.codex_home);
                [
                    run_sync_check("config", progress.clone(), || config_check(config)),
                    run_sync_check("auth", progress.clone(), || {
                        auth_check(config, &stored_auth)
                    }),
                    run_sync_check("network", progress.clone(), network_check),
                    run_sync_check("sandbox", progress.clone(), || sandbox_check(config)),
                    run_sync_check("terminal", progress.clone(), || terminal_check(no_color)),
                    run_sync_check("terminal title", progress.clone(), || {
                        terminal_title_check(config)
                    }),
                ]
            });
            let (
                sync_checks,
                updates_check,
                reachability_check,
                websocket_check,
                mcp_check,
                git_check,
                state_check,
                thread_inventory_check,
            ) = tokio::join!(
                async {
                    blocking_checks
                        .await
                        .expect("doctor blocking checks task panicked")
                },
                run_async_check("updates", progress.clone(), updates_check(config)),
                run_async_check(
                    "provider reachability",
                    progress.clone(),
                    provider_reachability_check(
                        config.http_client_factory(),
                        config.openai_base_url.as_deref(),
                    ),
                ),
                run_async_check(
                    "websocket",
                    progress.clone(),
                    websocket_reachability_check(config, Some(auth_manager)),
                ),
                run_async_check("MCP", progress.clone(), mcp_check(config)),
                run_async_check("git", progress.clone(), git_check(config.cwd.as_path())),
                run_async_check("state", progress.clone(), state_check(config)),
                run_async_check(
                    "thread inventory",
                    progress.clone(),
                    thread_inventory_check(config),
                ),
            );
            let [
                config_check,
                auth_check,
                network_check,
                sandbox_check,
                terminal_check,
                terminal_title_check,
            ] = sync_checks;
            checks.extend([
                config_check,
                auth_check,
                updates_check,
                network_check,
                websocket_check,
                mcp_check,
                sandbox_check,
                terminal_check,
                git_check,
                terminal_title_check,
                state_check,
                thread_inventory_check,
                reachability_check,
            ]);
        }
        Err(err) => {
            let fallback_cwd = interactive
                .cwd
                .clone()
                .unwrap_or_else(|| env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let config_check = run_sync_check("config", progress.clone(), || {
                DoctorCheck::new(
                    "config.load",
                    "config",
                    CheckStatus::Fail,
                    "config could not be loaded",
                )
                .detail(err.to_string())
                .remediation("Fix the reported config error, then rerun codex doctor.")
            });
            let blocking_progress = progress.clone();
            let no_color = command.no_color;
            let blocking_checks = tokio::task::spawn_blocking(move || {
                (
                    run_sync_check("network", blocking_progress.clone(), network_check),
                    run_sync_check("terminal", blocking_progress.clone(), || {
                        terminal_check(no_color)
                    }),
                    run_sync_check("state", blocking_progress, fallback_state_check),
                )
            });
            let (blocking_checks, git_check, reachability_check) = tokio::join!(
                blocking_checks,
                run_async_check("git", progress.clone(), git_check(fallback_cwd.as_path())),
                run_async_check(
                    "provider reachability",
                    progress.clone(),
                    provider_reachability_check(HttpClientFactory::new(), None),
                ),
            );
            let (network_check, terminal_check, state_check) =
                blocking_checks.expect("doctor fallback blocking checks task panicked");
            checks.extend([
                config_check,
                network_check,
                terminal_check,
                git_check,
                state_check,
                reachability_check,
            ]);
        }
    }

    progress.settle();

    let overall_status = overall_status(&checks);
    DoctorReport {
        schema_version: 1,
        generated_at: generated_at(),
        overall_status,
        codex_version: codex_utils_build_info::CODEX_VERSION.to_string(),
        checks,
    }
}

fn read_probe_file(path: &Path) -> std::io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut buffer = [0_u8; 1];
    let _ = file.read(&mut buffer)?;
    Ok(())
}

fn push_path_detail(details: &mut Vec<String>, label: &str, path: Option<&Path>) {
    match path {
        Some(path) => details.push(format!("{label}: {}", path.display())),
        None => details.push(format!("{label}: none")),
    }
}

fn human_output_options(command: &DoctorCommand) -> HumanOutputOptions {
    let term = env::var("TERM").ok();
    let color_enabled = should_enable_color(
        command.no_color,
        env::var_os("NO_COLOR").is_some(),
        term.as_deref(),
        std::io::stdout().is_terminal(),
        supports_color::on(Stream::Stdout).is_some(),
    );
    HumanOutputOptions {
        show_details: !command.summary,
        show_all: command.all,
        ascii: command.ascii,
        color_enabled,
    }
}

fn should_enable_color(
    no_color_flag: bool,
    no_color_env: bool,
    term: Option<&str>,
    stdout_is_tty: bool,
    stream_supports_color: bool,
) -> bool {
    !no_color_flag
        && !no_color_env
        && term != Some("dumb")
        && stdout_is_tty
        && stream_supports_color
}
