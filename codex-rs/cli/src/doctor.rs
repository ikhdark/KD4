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
use std::future::Future;
use std::io::IsTerminal;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::RootOptions;
use anyhow::Context;
use clap::Parser;
use codex_arg0::Arg0DispatchPaths;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::find_codex_home_async;
use codex_login::AuthManager;
use codex_http_client::HttpClientFactory;
use codex_login::load_auth_dot_json;
use codex_utils_cli::CliConfigOverrides;
use serde::Serialize;
use supports_color::Stream;

mod auth;
mod config;
mod desktop;
mod git;
mod installation;
mod json;
mod mcp;
mod network;
mod output;
mod progress;
mod redaction;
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
use progress::DoctorProgress;
use progress::doctor_progress;
use runtime::runtime_check;
use runtime::search_check;
use state::fallback_state_check;
use state::state_check;
use system::system_check;
use terminal::terminal_check;
use thread_inventory::thread_inventory_check;
use title::terminal_title_check;
use updates::updates_check;

const SLOW_CHECK_PROGRESS_THRESHOLD: Duration = Duration::from_secs(2);
const SLOW_CHECK_PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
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

/// Typed observations for the human report; never infer a status from redacted text.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CheckHighlight {
    UpdateAvailable,
    DatabasesHealthy,
    SandboxAccess,
}

/// Machine-readable doctor output shared by human and JSON renderers.
///
/// The schema is intentionally flat: each check carries its own category,
/// status, details, remediation, and duration so support tooling can filter or
/// redact individual rows without understanding the renderer's section layout.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorReport {
    schema_version: u32,
    generated_at: String,
    overall_status: CheckStatus,
    codex_version: String,
    checks: Vec<DoctorCheck>,
}

/// One diagnostic result in the doctor report.
///
/// Summaries are safe for compact human output. Details may include local paths
/// or command output and are redacted before rendering or JSON serialization.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorCheck {
    id: String,
    category: String,
    status: CheckStatus,
    #[serde(skip)]
    highlight: Option<CheckHighlight>,
    summary: String,
    details: Vec<String>,
    issues: Vec<DoctorIssue>,
    remediation: Option<String>,
    duration_ms: u64,
}

/// Structured cause/remedy metadata for a non-ok doctor check.
///
/// Human output uses issues to make warnings and failures self-explanatory:
/// the row headline says what is wrong, matching detail rows show measured vs.
/// expected values, and remedies are printed as explicit next actions.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DoctorIssue {
    severity: CheckStatus,
    cause: String,
    measured: Option<String>,
    expected: Option<String>,
    remedy: Option<String>,
    fields: Vec<String>,
}

impl DoctorIssue {
    fn new(severity: CheckStatus, cause: impl Into<String>) -> Self {
        Self {
            severity,
            cause: cause.into(),
            measured: None,
            expected: None,
            remedy: None,
            fields: Vec::new(),
        }
    }

    fn measured(mut self, measured: impl Into<String>) -> Self {
        self.measured = Some(measured.into());
        self
    }

    fn expected(mut self, expected: impl Into<String>) -> Self {
        self.expected = Some(expected.into());
        self
    }

    fn remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = Some(remedy.into());
        self
    }

    fn field(mut self, field: impl Into<String>) -> Self {
        self.fields.push(field.into());
        self
    }
}

impl DoctorCheck {
    fn new(
        id: impl Into<String>,
        category: impl Into<String>,
        status: CheckStatus,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            category: category.into(),
            status,
            highlight: None,
            summary: summary.into(),
            details: Vec::new(),
            issues: Vec::new(),
            remediation: None,
            duration_ms: 0,
        }
    }

    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.details.push(detail.into());
        self
    }

    fn details(mut self, details: Vec<String>) -> Self {
        self.details.extend(details);
        self
    }

    fn remediation(mut self, remediation: impl Into<String>) -> Self {
        self.remediation = Some(remediation.into());
        self
    }

    fn issue(mut self, issue: DoctorIssue) -> Self {
        self.issues.push(issue);
        self
    }
}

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

async fn load_config(
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
) -> anyhow::Result<Config> {
    load_config_for_home(
        root_config_overrides,
        interactive,
        arg0_paths,
        find_codex_home_async().await?.to_path_buf(),
    )
    .await
}

async fn load_config_for_home(
    root_config_overrides: CliConfigOverrides,
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
    codex_home: PathBuf,
) -> anyhow::Result<Config> {
    let cli_kv_overrides = root_config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;

    let overrides = ConfigOverrides {
        ..config_overrides_from_interactive(interactive, arg0_paths)
    };
    ConfigBuilder::default()
        .codex_home(codex_home)
        .cli_overrides(cli_kv_overrides)
        .harness_overrides(overrides)
        .strict_config(interactive.strict_config)
        .build()
        .await
        .context("failed to load Codex config")
}

fn config_overrides_from_interactive(
    interactive: &RootOptions,
    arg0_paths: &Arg0DispatchPaths,
) -> ConfigOverrides {
    ConfigOverrides {
        model: interactive.model.clone(),
        cwd: interactive.cwd.clone(),
        approval_policy: interactive.approval_policy.map(Into::into),
        default_permissions: interactive.permissions.clone(),
        codex_self_exe: arg0_paths.codex_self_exe.clone(),
        additional_writable_roots: interactive.add_dir.clone(),
        ..Default::default()
    }
}

fn run_sync_check(
    label: &'static str,
    progress: Arc<dyn DoctorProgress>,
    f: impl FnOnce() -> DoctorCheck,
) -> DoctorCheck {
    progress.begin(label);
    let start = Instant::now();
    let mut check = f();
    check.duration_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
    check
}

async fn run_async_check<Fut>(
    label: &'static str,
    progress: Arc<dyn DoctorProgress>,
    future: Fut,
) -> DoctorCheck
where
    Fut: Future<Output = DoctorCheck>,
{
    progress.begin(label);
    let start = Instant::now();
    tokio::pin!(future);
    let mut progress_interval = tokio::time::interval(SLOW_CHECK_PROGRESS_INTERVAL);
    progress_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            mut check = &mut future => {
                check.duration_ms = start.elapsed().as_millis().try_into().unwrap_or(u64::MAX);
                return check;
            }
            _ = progress_interval.tick() => {
                let elapsed = start.elapsed();
                if elapsed >= SLOW_CHECK_PROGRESS_THRESHOLD {
                    progress.heartbeat(label, elapsed);
                }
            }
        }
    }
}

fn overall_status(checks: &[DoctorCheck]) -> CheckStatus {
    if checks.iter().any(|check| check.status == CheckStatus::Fail) {
        CheckStatus::Fail
    } else if checks
        .iter()
        .any(|check| check.status == CheckStatus::Warning)
    {
        CheckStatus::Warning
    } else {
        CheckStatus::Ok
    }
}

fn generated_at() -> String {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(duration) => {
            let seconds = duration.as_secs();
            format!("{seconds}s since unix epoch")
        }
        Err(_) => "unknown".to_string(),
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

