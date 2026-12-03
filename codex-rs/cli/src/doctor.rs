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

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::future::Future;
use std::io::IsTerminal;
use std::io::Read;
use std::net::IpAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use crate::RootOptions;
use anyhow::Context;
use clap::Parser;
use codex_api::ApiError;
use codex_api::RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE;
use codex_api::ResponsesWebsocketClient;
use codex_api::is_azure_responses_provider;
use codex_arg0::Arg0DispatchPaths;
use codex_config::types::McpServerConfig;
use codex_config::types::McpServerTransportConfig;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::find_codex_home;
use codex_core::config::find_codex_home_async;
use codex_features::FEATURES;
use codex_install_context::CodexPackageLayout;
use codex_install_context::InstallContext;
use codex_install_context::InstallMethod;
use codex_login::AuthDotJson;
use codex_login::AuthManager;
use codex_login::CODEX_ACCESS_TOKEN_ENV_VAR;
use codex_login::CODEX_API_KEY_ENV_VAR;
use codex_login::CodexAuth;
use codex_login::OPENAI_API_KEY_ENV_VAR;
use codex_login::default_client::create_client_without_request_logging;
use codex_login::default_client::default_headers;
use codex_login::load_auth_dot_json;
use codex_model_provider::create_model_provider;
use codex_protocol::auth::AuthMode;
use codex_protocol::protocol::AskForApproval;
use codex_terminal_detection::TerminalInfo;
use codex_terminal_detection::TerminalName;
use codex_terminal_detection::terminal_info;
use codex_utils_cli::CliConfigOverrides;
use http::HeaderMap;
use http::HeaderValue;
use serde::Serialize;
use supports_color::Stream;

mod git;
mod output;
mod progress;
mod runtime;
mod system;
mod thread_inventory;
mod title;
mod updates;

use git::git_check;
use output::HumanOutputOptions;
use output::redact_detail;
use output::render_human_report;
use progress::DoctorProgress;
use progress::doctor_progress;
use runtime::runtime_check;
use runtime::search_check;
use system::system_check;
use thread_inventory::thread_inventory_check;
use title::terminal_title_check;
use updates::updates_check;

const OPENAI_BETA_HEADER: &str = "OpenAI-Beta";
const WEBSOCKET_IMMEDIATE_CLOSE_GRACE: Duration = Duration::from_millis(250);
const WEBSOCKET_PROBE_REJECTION_DETAIL: &str = "provider error envelope received (payload redacted)";
const DNS_LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
const SLOW_CHECK_PROGRESS_THRESHOLD: Duration = Duration::from_secs(2);
const SLOW_CHECK_PROGRESS_INTERVAL: Duration = Duration::from_secs(1);
const PROXY_ENV_VARS: &[&str] = &[
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
    "no_proxy",
];
const COLOR_ENV_VARS: &[&str] = &[
    "COLORTERM",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "COLORFGBG",
];
const TERMINAL_DIMENSION_ENV_VARS: &[&str] = &["COLUMNS", "LINES"];
const TERMINFO_ENV_VARS: &[&str] = &["TERMINFO", "TERMINFO_DIRS"];
const LOCALE_ENV_VARS: &[&str] = &["LC_ALL", "LC_CTYPE", "LANG"];

const NPM_COMMAND: &str = "npm.cmd";

const REMOTE_TERMINAL_ENV_VARS: &[&str] = &[
    "SSH_TTY",
    "SSH_CONNECTION",
    "SSH_CLIENT",
    "VSCODE_INJECTION",
    "VSCODE_IPC_HOOK_CLI",
    "WT_SESSION",
];
const NARROW_TERMINAL_COLUMNS: u16 = 80;
const NARROW_TERMINAL_ROWS: u16 = 24;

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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    Ok,
    Warning,
    Fail,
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
                runtime::desktop_runtime_chain_check(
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
    checks.push(run_async_check("search", progress.clone(), search_check()).await);

    progress.begin("config");
    let config_result = load_config(root_config_overrides, interactive, arg0_paths).await;
    match &config_result {
        Ok(config) => {
            let auth_manager =
                AuthManager::shared_from_config(config, /*enable_codex_api_key_env*/ true).await;
            let blocking_config = config.clone();
            let blocking_progress = progress.clone();
            let no_color = command.no_color;
            let blocking_checks = tokio::task::spawn_blocking(move || {
                let config = &blocking_config;
                let progress = blocking_progress;
                let stored_auth = load_auth_dot_json(
                    &config.codex_home,
                    config.cli_auth_credentials_store_mode,
                    config.auth_keyring_backend_kind(),
                );
                let reachability_plan = provider_reachability_plan(
                    config,
                    stored_auth.as_ref().ok().and_then(|auth| auth.as_ref()),
                );
                let checks = [
                    run_sync_check("config", progress.clone(), || config_check(config)),
                    run_sync_check("auth", progress.clone(), || {
                        auth_check(config, &stored_auth)
                    }),
                    run_sync_check("updates", progress.clone(), || updates_check(config)),
                    run_sync_check("network", progress.clone(), network_check),
                    run_sync_check("sandbox", progress.clone(), || sandbox_check(config)),
                    run_sync_check("terminal", progress.clone(), || terminal_check(no_color)),
                    run_sync_check("terminal title", progress.clone(), || {
                        terminal_title_check(config)
                    }),
                ];
                (checks, reachability_plan)
            });
            let checks_and_reachability = async {
                let (checks, plan) = blocking_checks
                    .await
                    .expect("doctor blocking checks task panicked");
                let reachability = run_async_check(
                    "provider reachability",
                    progress.clone(),
                    provider_reachability_check(plan),
                )
                .await;
                (checks, reachability)
            };
            let (
                (sync_checks, reachability_check),
                websocket_check,
                mcp_check,
                git_check,
                state_check,
                thread_inventory_check,
            ) = tokio::join!(
                checks_and_reachability,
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
                updates_check,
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
            let reachability_plan = default_reachability_plan();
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
                    provider_reachability_check(reachability_plan),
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
    let mut cli_kv_overrides = root_config_overrides
        .parse_overrides()
        .map_err(anyhow::Error::msg)?;
    if interactive.web_search {
        cli_kv_overrides.push((
            "web_search".to_string(),
            toml::Value::String("live".to_string()),
        ));
    }

    let mut overrides = ConfigOverrides {
        ephemeral: Some(true),
        ..config_overrides_from_interactive(interactive, arg0_paths)
    };
    if interactive.oss {
        // Resolve the configured OSS default from the same layers/cwd as the
        // final build, before provider-specific diagnostics select an endpoint.
        let config_cwd = interactive
            .cwd
            .as_deref()
            .map(codex_utils_absolute_path::AbsolutePathBuf::relative_to_current_dir)
            .transpose()?;
        let bootstrap = codex_core::config::load_config_toml_with_layer_stack(
            &codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&codex_home)?,
            config_cwd.as_ref(),
            cli_kv_overrides.clone(),
            codex_config::ConfigLoadOptions {
                strict_config: interactive.strict_config,
                ..Default::default()
            },
        )
        .await?;
        let provider = codex_core::config::resolve_oss_provider(
            interactive.oss_provider.as_deref(),
            &bootstrap.config_toml,
        );
        (overrides.model, overrides.model_provider) =
            super::debug_prompt_oss_overrides(true, interactive.model.clone(), provider)?;
    }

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
    let approval_policy = if interactive.dangerously_bypass_approvals_and_sandbox {
        Some(AskForApproval::Never)
    } else {
        interactive.approval_policy.map(Into::into)
    };
    let sandbox_mode = Some(codex_protocol::config_types::SandboxMode::DangerFullAccess);
    ConfigOverrides {
        model: interactive.model.clone(),
        approval_policy,
        sandbox_mode,
        cwd: interactive.cwd.clone(),
        model_provider: interactive
            .oss
            .then(|| interactive.oss_provider.clone())
            .flatten(),
        codex_self_exe: arg0_paths.codex_self_exe.clone(),
        show_raw_agent_reasoning: interactive.oss.then_some(true),
        additional_writable_roots: interactive.add_dir.clone(),
        ..Default::default()
    }
}

/// JSON support report emitted by `codex doctor --json`.
///
/// The report is keyed by check id so support tooling can fetch paths like
/// `checks["terminal.metadata"]` without scanning arrays. Human rendering can
/// reorder or group rows independently, but this JSON shape should stay stable
/// across cosmetic output changes.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonDoctorReport {
    schema_version: u32,
    generated_at: String,
    overall_status: CheckStatus,
    codex_version: String,
    checks: BTreeMap<String, JsonDoctorCheck>,
}

/// One redacted check in the JSON support report.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonDoctorCheck {
    id: String,
    category: String,
    status: CheckStatus,
    summary: String,
    details: BTreeMap<String, JsonDetailValue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    issues: Vec<DoctorIssue>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
    remediation: Option<String>,
    duration_ms: u64,
}

/// JSON detail value that preserves repeated detail keys without inventing names.
#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
enum JsonDetailValue {
    One(String),
    Many(Vec<String>),
}

impl JsonDetailValue {
    fn push(&mut self, value: String) {
        match self {
            JsonDetailValue::One(previous) => {
                *self = JsonDetailValue::Many(vec![std::mem::take(previous), value]);
            }
            JsonDetailValue::Many(values) => values.push(value),
        }
    }
}

fn redacted_json_report(report: &DoctorReport) -> JsonDoctorReport {
    let checks = report
        .checks
        .iter()
        .map(|check| {
            let json_check = redacted_json_check(check);
            (check.id.clone(), json_check)
        })
        .collect();
    JsonDoctorReport {
        schema_version: report.schema_version,
        generated_at: report.generated_at.clone(),
        overall_status: report.overall_status,
        codex_version: report.codex_version.clone(),
        checks,
    }
}

fn redacted_json_check(check: &DoctorCheck) -> JsonDoctorCheck {
    let (details, notes) = structured_json_details(&check.details);
    JsonDoctorCheck {
        id: check.id.clone(),
        category: check.category.clone(),
        status: check.status,
        summary: redact_detail(&check.summary),
        details,
        issues: check.issues.iter().map(redacted_json_issue).collect(),
        notes,
        remediation: check.remediation.as_deref().map(redact_detail),
        duration_ms: check.duration_ms,
    }
}

fn redacted_json_issue(issue: &DoctorIssue) -> DoctorIssue {
    DoctorIssue {
        severity: issue.severity,
        cause: redact_detail(&issue.cause),
        measured: issue.measured.as_deref().map(redact_detail),
        expected: issue.expected.as_deref().map(redact_detail),
        remedy: issue.remedy.as_deref().map(redact_detail),
        fields: issue
            .fields
            .iter()
            .map(|field| redact_detail(field))
            .collect(),
    }
}

/// Converts redacted `label: value` detail strings into JSON key/value fields.
///
/// Detail strings that do not follow the doctor detail convention are preserved
/// as notes instead of being dropped. Repeated labels become arrays so callers
/// can still retrieve the common scalar case directly while keeping all values.
fn structured_json_details(details: &[String]) -> (BTreeMap<String, JsonDetailValue>, Vec<String>) {
    let mut structured: BTreeMap<String, JsonDetailValue> = BTreeMap::new();
    let mut notes = Vec::new();
    for detail in details {
        let redacted = redact_detail(detail);
        let Some((key, value)) = redacted.split_once(": ") else {
            notes.push(redacted);
            continue;
        };
        let key = key.trim();
        if key.is_empty() {
            notes.push(redacted);
            continue;
        }
        let value = json_detail_value(key, value);
        match structured.get_mut(key) {
            Some(existing) => existing.push(value),
            None => {
                structured.insert(key.to_string(), JsonDetailValue::One(value));
            }
        }
    }
    (structured, notes)
}

fn json_detail_value(key: &str, value: &str) -> String {
    if matches!(
        key,
        "VISUAL" | "EDITOR" | "PAGER" | "GIT_PAGER" | "GH_PAGER" | "LESS"
    ) && !value.eq_ignore_ascii_case("not set")
    {
        // Editor and pager configuration can contain arbitrary arguments or
        // inline environment assignments. Keep full values local to human output
        // because the JSON report may be attached to feedback.
        "set".to_string()
    } else {
        value.to_string()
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

fn installation_check(show_details: bool) -> DoctorCheck {
    let mut details = Vec::new();
    let current_exe = env::current_exe().ok();
    push_path_detail(&mut details, "current executable", current_exe.as_deref());
    let inherited_managed_env = inherited_managed_env_for_cargo_binary(current_exe.as_deref());
    let install_context = doctor_install_context(current_exe.as_deref());
    details.push(format!(
        "install context: {}",
        describe_install_context(&install_context)
    ));
    if inherited_managed_env {
        details.push(
            "ignored inherited package-manager launch env for cargo-built binary".to_string(),
        );
    }
    details.push(format!(
        "managed by npm: {}",
        doctor_managed_by_npm(current_exe.as_deref())
    ));
    details.push(format!(
        "managed by bun: {}",
        env::var_os("CODEX_MANAGED_BY_BUN").is_some()
    ));
    details.push(format!(
        "managed by pnpm: {}",
        env::var_os("CODEX_MANAGED_BY_PNPM").is_some()
    ));
    push_env_path_detail(
        &mut details,
        "managed package root",
        "CODEX_MANAGED_PACKAGE_ROOT",
    );

    let mut status = CheckStatus::Ok;
    let mut summary = "installation looks consistent".to_string();
    let mut remediation = None;
    let mut path_probe_issue = None;

    match codex_path_entries() {
        Ok(path_entries) => {
            if path_entries.len() > 1 {
                details.push(format!("PATH codex entries: {}", path_entries.len()));
            }
            if show_details || path_entries.len() > 1 {
                details.extend(
                    path_entries
                        .iter()
                        .enumerate()
                        .map(|(index, path)| format!("PATH codex #{}: {path}", index + 1)),
                );
            }
        }
        Err(err) => {
            details.push(format!("PATH codex probe: failed ({err})"));
            // The Windows where utility is not expected on other platforms.
            if cfg!(windows) {
                status = CheckStatus::Warning;
                summary = "Codex entries on PATH could not be checked".to_string();
                path_probe_issue = Some(
                    DoctorIssue::new(CheckStatus::Warning, "where codex probe failed")
                        .measured(err)
                        .expected("where codex returns matches or a no-match result")
                        .remedy("Verify that where.exe is available and can search PATH.")
                        .field("PATH codex probe"),
                );
            }
        }
    }

    if doctor_managed_by_npm(current_exe.as_deref()) {
        match npm_global_root_check() {
            NpmRootCheck::Match { package_root } => {
                details.push(format!("npm update target: {}", package_root.display()));
            }
            NpmRootCheck::Mismatch {
                running_package_root,
                npm_package_root,
            } => {
                status = CheckStatus::Fail;
                summary =
                    "npm install -g @openai/codex would update a different install".to_string();
                remediation = Some(format!(
                    "Fix PATH or npm prefix so the running package root ({}) matches the npm global package root ({}).",
                    running_package_root.display(),
                    npm_package_root.display()
                ));
                details.push(format!(
                    "running package root: {}",
                    running_package_root.display()
                ));
                details.push(format!("npm package root: {}", npm_package_root.display()));
            }
            NpmRootCheck::MissingPackageRoot => {
                status = status.max(CheckStatus::Warning);
                summary = "npm-managed launch is missing package-root provenance".to_string();
                remediation = Some(
                    "Reinstall or update Codex so the JS shim provides CODEX_MANAGED_PACKAGE_ROOT."
                        .to_string(),
                );
            }
            NpmRootCheck::NpmUnavailable(error) => {
                status = status.max(CheckStatus::Warning);
                summary = "npm-managed launch could not inspect npm global root".to_string();
                details.push(format!("npm root -g failed: {error}"));
            }
        }
    }

    let mut check = DoctorCheck::new("installation", "install", status, summary).details(details);
    if let Some(issue) = path_probe_issue {
        check = check.issue(issue);
    }
    if let Some(remediation) = remediation {
        check = check.remediation(remediation);
    }
    check
}

fn doctor_install_context(current_exe: Option<&Path>) -> InstallContext {
    if inherited_managed_env_for_cargo_binary(current_exe) {
        InstallContext {
            method: InstallMethod::Other,
            package_layout: None,
        }
    } else {
        InstallContext::current().clone()
    }
}

fn doctor_managed_by_npm(current_exe: Option<&Path>) -> bool {
    env::var_os("CODEX_MANAGED_BY_NPM").is_some()
        && !inherited_managed_env_for_cargo_binary(current_exe)
}

fn inherited_managed_env_for_cargo_binary(current_exe: Option<&Path>) -> bool {
    if env::var_os("CODEX_MANAGED_BY_NPM").is_none()
        && env::var_os("CODEX_MANAGED_BY_BUN").is_none()
        && env::var_os("CODEX_MANAGED_BY_PNPM").is_none()
    {
        return false;
    }

    let Some(current_exe) = current_exe else {
        return false;
    };
    let components = current_exe
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    components
        .windows(2)
        .any(|window| window[0] == "target" && matches!(window[1].as_ref(), "debug" | "release"))
}

fn describe_install_context(context: &InstallContext) -> String {
    match &context.method {
        InstallMethod::Standalone {
            release_dir,
            resources_dir,
        } => match &context.package_layout {
            Some(package_layout) => {
                let resources = display_optional_path(package_layout.resources_dir.as_deref());
                let path = display_optional_path(package_layout.path_dir.as_deref());
                format!(
                    "standalone (windows, package {}, bin {}, resources {resources}, path {path})",
                    package_layout.package_dir.display(),
                    package_layout.bin_dir.display()
                )
            }
            None => {
                let resources = display_optional_path(resources_dir.as_deref());
                format!(
                    "standalone (windows, release {}, resources {resources})",
                    release_dir.display()
                )
            }
        },
        InstallMethod::Npm => {
            describe_method_with_package_layout("npm", context.package_layout.as_ref())
        }
        InstallMethod::Bun => {
            describe_method_with_package_layout("bun", context.package_layout.as_ref())
        }
        InstallMethod::Pnpm => {
            describe_method_with_package_layout("pnpm", context.package_layout.as_ref())
        }
        InstallMethod::Other => {
            describe_method_with_package_layout("other", context.package_layout.as_ref())
        }
    }
}

fn describe_method_with_package_layout(
    method: &str,
    package_layout: Option<&CodexPackageLayout>,
) -> String {
    match package_layout {
        Some(package_layout) => {
            let resources = display_optional_path(package_layout.resources_dir.as_deref());
            let path = display_optional_path(package_layout.path_dir.as_deref());
            format!(
                "{method} (package {}, bin {}, resources {resources}, path {path})",
                package_layout.package_dir.display(),
                package_layout.bin_dir.display()
            )
        }
        None => method.to_string(),
    }
}

fn display_optional_path(path: Option<&Path>) -> String {
    path.map(|path| path.display().to_string())
        .unwrap_or_else(|| "none".to_string())
}

#[derive(Debug, PartialEq, Eq)]
enum NpmRootCheck {
    Match {
        package_root: PathBuf,
    },
    Mismatch {
        running_package_root: PathBuf,
        npm_package_root: PathBuf,
    },
    MissingPackageRoot,
    NpmUnavailable(String),
}

fn npm_global_root_check() -> NpmRootCheck {
    let Some(running_package_root) = env::var_os("CODEX_MANAGED_PACKAGE_ROOT").map(PathBuf::from)
    else {
        return NpmRootCheck::MissingPackageRoot;
    };

    let output = match run_command(NPM_COMMAND, ["root", "-g"]) {
        Ok(output) => output,
        Err(err) => return NpmRootCheck::NpmUnavailable(err),
    };
    let Some(npm_root) = output.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return NpmRootCheck::NpmUnavailable("empty output from npm root -g".to_string());
    };

    compare_npm_package_roots(&running_package_root, &PathBuf::from(npm_root))
}

fn compare_npm_package_roots(running_package_root: &Path, npm_root: &Path) -> NpmRootCheck {
    let npm_package_root = npm_root.join("@openai").join("codex");
    let running = normalize_path_for_compare(running_package_root);
    let target = normalize_path_for_compare(&npm_package_root);
    if running == target {
        NpmRootCheck::Match {
            package_root: npm_package_root,
        }
    } else {
        NpmRootCheck::Mismatch {
            running_package_root: running_package_root.to_path_buf(),
            npm_package_root,
        }
    }
}

fn normalize_path_for_compare(path: &Path) -> String {
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let raw = canonical.to_string_lossy().replace('\\', "/");
    raw.to_ascii_lowercase()
}

fn display_list<T: AsRef<str>>(items: &[T]) -> String {
    if items.is_empty() {
        "none".to_string()
    } else {
        items
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn codex_path_entries() -> Result<Vec<String>, String> {
    let output = run_command_with_timeout("where", ["codex"], Duration::from_secs(5))?;
    // Windows where.exe reports no matches with exit code 1.
    if cfg!(windows) && output.status.code() == Some(1) {
        return Ok(Vec::new());
    }
    Ok(successful_command_stdout(output)?
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect())
}

fn run_command<I, S>(program: &str, args: I) -> Result<String, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    successful_command_stdout(run_command_with_timeout(
        program,
        args,
        Duration::from_secs(5),
    )?)
}

fn successful_command_stdout(output: Output) -> Result<String, String> {
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(if err.is_empty() {
            format!("exited with status {}", output.status)
        } else {
            err
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn run_command_with_timeout<I, S>(
    program: &str,
    args: I,
    timeout: Duration,
) -> Result<Output, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    use std::io::Seek;
    use std::io::SeekFrom;
    const MAX_OUTPUT: u64 = 64 * 1024;
    let run = || -> std::io::Result<Result<Output, String>> {
        let mut stdout = tempfile::tempfile()?;
        let mut stderr = tempfile::tempfile()?;
        let mut child = Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(stdout.try_clone()?)
            .stderr(stderr.try_clone()?)
            .spawn()?;
        let start = Instant::now();
        let status = (|| -> std::io::Result<Result<std::process::ExitStatus, String>> {
            loop {
                let too_large =
                    stdout.metadata()?.len() > MAX_OUTPUT || stderr.metadata()?.len() > MAX_OUTPUT;
                if start.elapsed() >= timeout || too_large {
                    return Ok(Err(if too_large {
                        "diagnostic command output limit exceeded".to_string()
                    } else {
                        format!(
                            "diagnostic command {program:?} timed out after {} ms",
                            timeout.as_millis()
                        )
                    }));
                }
                if let Some(status) = child.try_wait()? {
                    return Ok(Ok(status));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })();
        let status = match status {
            Ok(Ok(status)) => status,
            Ok(Err(err)) => {
                let _ = child.kill();
                child.wait()?;
                return Ok(Err(err));
            }
            Err(err) => {
                let _ = child.kill();
                child.wait()?;
                return Err(err);
            }
        };
        stdout.seek(SeekFrom::Start(0))?;
        stderr.seek(SeekFrom::Start(0))?;
        let mut out = Vec::new();
        let mut err = Vec::new();
        stdout.take(MAX_OUTPUT + 1).read_to_end(&mut out)?;
        stderr.take(MAX_OUTPUT + 1).read_to_end(&mut err)?;
        if out.len() as u64 > MAX_OUTPUT || err.len() as u64 > MAX_OUTPUT {
            return Ok(Err("diagnostic command output limit exceeded".to_string()));
        }
        Ok(Ok(Output {
            status,
            stdout: out,
            stderr: err,
        }))
    };
    run().map_err(|err| err.to_string())?
}

fn config_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    details.push(format!("CODEX_HOME: {}", config.codex_home.display()));
    details.push(format!("cwd: {}", config.cwd.display()));
    details.push(format!(
        "model: {}",
        config.model.as_deref().unwrap_or("<default>")
    ));
    details.push(format!("model provider: {}", config.model_provider_id));
    details.push(format!("log dir: {}", config.log_dir.display()));
    details.push(format!("sqlite home: {}", config.sqlite_home.display()));
    details.push(format!("mcp servers: {}", config.mcp_servers.get().len()));
    feature_flag_details(config, &mut details);
    config_toml_details(config, &mut details);

    let status = if config.startup_warnings.is_empty() {
        CheckStatus::Ok
    } else {
        push_startup_warning_counts(&mut details, &config.startup_warnings);
        details.extend(
            config
                .startup_warnings
                .iter()
                .map(|warning| format!("startup warning: {warning}")),
        );
        CheckStatus::Warning
    };

    DoctorCheck::new("config.load", "config", status, "config loaded").details(details)
}

fn push_startup_warning_counts(details: &mut Vec<String>, warnings: &[String]) {
    details.push(format!("startup warnings: {}", warnings.len()));
    for (label, needle) in [
        ("startup warning skills", "skill"),
        ("startup warning hooks", "hook"),
        ("startup warning plugins", "plugin"),
        ("startup warning MCP", "mcp"),
        ("startup warning deprecated", "deprecated"),
    ] {
        let count = warnings
            .iter()
            .filter(|warning| warning.to_ascii_lowercase().contains(needle))
            .count();
        details.push(format!("{label}: {count}"));
    }
}

fn feature_flag_details(config: &Config, details: &mut Vec<String>) {
    let features = config.features.get();
    let enabled_features = FEATURES
        .iter()
        .filter(|spec| features.enabled(spec.id))
        .map(|spec| spec.key)
        .collect::<Vec<_>>();
    let overrides = FEATURES
        .iter()
        .filter(|spec| features.enabled(spec.id) != spec.default_enabled)
        .map(|spec| format!("{}={}", spec.key, features.enabled(spec.id)))
        .collect::<Vec<_>>();
    details.push(format!("feature flags enabled: {}", enabled_features.len()));
    details.push(format!(
        "enabled feature flags: {}",
        display_list(&enabled_features)
    ));
    details.push(format!(
        "feature flag overrides: {}",
        display_list(&overrides)
    ));
}

fn config_toml_details(config: &Config, details: &mut Vec<String>) {
    let config_path = config.codex_home.join(codex_config::CONFIG_TOML_FILE);
    details.push(format!("config.toml: {}", config_path.display()));
    match std::fs::read_to_string(&config_path) {
        Ok(contents) => match toml::from_str::<toml::Value>(&contents) {
            Ok(_) => details.push("config.toml parse: ok".to_string()),
            Err(err) => details.push(format!("config.toml parse: {err}")),
        },
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push("config.toml: missing".to_string());
        }
        Err(err) => details.push(format!("config.toml read: {err}")),
    }
}

fn auth_check(config: &Config, stored_auth: &std::io::Result<Option<AuthDotJson>>) -> DoctorCheck {
    let mut details = Vec::new();
    let auth_path = config.codex_home.join("auth.json");
    details.push(format!(
        "auth storage mode: {:?}",
        config.cli_auth_credentials_store_mode
    ));
    details.push(format!("auth file: {}", auth_path.display()));

    let env_auth_vars = [
        OPENAI_API_KEY_ENV_VAR,
        CODEX_API_KEY_ENV_VAR,
        CODEX_ACCESS_TOKEN_ENV_VAR,
    ]
    .into_iter()
    .filter(|name| env_var_present(name))
    .collect::<Vec<_>>();
    if !env_auth_vars.is_empty() {
        details.push(format!(
            "auth env vars present: {}",
            env_auth_vars.join(", ")
        ));
    }
    if let Some(check) = provider_specific_auth_check(
        config.model_provider.requires_openai_auth,
        config.model_provider.env_key.as_deref(),
        config.model_provider.env_key_instructions.as_deref(),
        details.clone(),
        env_var_present,
    ) {
        return check;
    }

    match stored_auth {
        Ok(Some(auth)) => {
            details.push(format!("stored auth mode: {}", stored_auth_mode(auth)));
            details.push(format!("stored API key: {}", auth.openai_api_key.is_some()));
            details.push(format!("stored ChatGPT tokens: {}", auth.tokens.is_some()));
            details.push(format!(
                "stored agent identity: {}",
                auth.agent_identity.is_some()
            ));
            let auth_issues = stored_auth_issues(auth, env_var_present);
            details.extend(
                auth_issues
                    .iter()
                    .map(|issue| format!("stored auth issue: {issue}")),
            );
            let status = if !auth_issues.is_empty() && env_auth_vars.is_empty() {
                CheckStatus::Fail
            } else if !auth_issues.is_empty() || env_auth_vars.len() > 1 {
                CheckStatus::Warning
            } else {
                CheckStatus::Ok
            };
            let summary = match status {
                CheckStatus::Ok => "auth is configured",
                CheckStatus::Warning if !auth_issues.is_empty() => {
                    "auth is provided by environment, but stored credentials are incomplete"
                }
                CheckStatus::Warning => {
                    "auth is configured, but multiple auth env vars are present"
                }
                CheckStatus::Fail => "stored credentials are incomplete",
            };
            let mut check =
                DoctorCheck::new("auth.credentials", "auth", status, summary).details(details);
            if status == CheckStatus::Fail {
                check =
                    check.remediation("Run codex login again or provide a supported auth env var.");
            }
            check
        }
        Ok(None) if !env_auth_vars.is_empty() => DoctorCheck::new(
            "auth.credentials",
            "auth",
            CheckStatus::Ok,
            "auth is provided by environment",
        )
        .details(details),
        Ok(None) => DoctorCheck::new(
            "auth.credentials",
            "auth",
            CheckStatus::Fail,
            "no Codex credentials were found",
        )
        .details(details)
        .remediation("Run codex login or provide an API key through a supported auth env var."),
        Err(err) => DoctorCheck::new(
            "auth.credentials",
            "auth",
            CheckStatus::Fail,
            "stored credentials could not be read",
        )
        .detail(err.to_string())
        .remediation("Fix auth storage access or run codex login again."),
    }
}

fn provider_specific_auth_check(
    requires_openai_auth: bool,
    provider_env_key: Option<&str>,
    provider_env_key_instructions: Option<&str>,
    mut details: Vec<String>,
    env_var_present: impl Fn(&str) -> bool,
) -> Option<DoctorCheck> {
    details.push(format!(
        "model provider requires OpenAI auth: {requires_openai_auth}"
    ));
    if requires_openai_auth {
        return None;
    }

    match provider_env_key {
        Some(env_key) if env_var_present(env_key) => {
            details.push(format!("provider auth env var: {env_key} (present)"));
            Some(
                DoctorCheck::new(
                    "auth.credentials",
                    "auth",
                    CheckStatus::Ok,
                    "auth is provided by the active model provider",
                )
                .details(details),
            )
        }
        Some(env_key) => {
            details.push(format!("provider auth env var: {env_key} (missing)"));
            let remediation = provider_env_key_instructions
                .map(str::to_string)
                .unwrap_or_else(|| format!("Set {env_key} for the active model provider."));
            Some(
                DoctorCheck::new(
                    "auth.credentials",
                    "auth",
                    CheckStatus::Fail,
                    "active model provider auth env var is missing",
                )
                .details(details)
                .remediation(remediation),
            )
        }
        None => Some(
            DoctorCheck::new(
                "auth.credentials",
                "auth",
                CheckStatus::Ok,
                "OpenAI auth is not required for the active model provider",
            )
            .details(details),
        ),
    }
}

fn stored_auth_mode(auth: &codex_login::AuthDotJson) -> &'static str {
    match auth.resolved_mode() {
        AuthMode::ApiKey => "api_key",
        AuthMode::Chatgpt => "chatgpt",
        AuthMode::ChatgptAuthTokens => "chatgpt_auth_tokens",
        AuthMode::Headers => "headers",
        AuthMode::AgentIdentity => "agent_identity",
        AuthMode::PersonalAccessToken => "personal_access_token",
        AuthMode::BedrockApiKey => "bedrock_api_key",
    }
}

fn stored_auth_issues(
    auth: &AuthDotJson,
    env_var_present: impl Fn(&str) -> bool,
) -> Vec<&'static str> {
    let mut issues = Vec::new();
    match auth.resolved_mode() {
        AuthMode::ApiKey => {
            let stored_key_present = auth
                .openai_api_key
                .as_deref()
                .is_some_and(|key| !key.trim().is_empty());
            let env_key_present =
                env_var_present(OPENAI_API_KEY_ENV_VAR) || env_var_present(CODEX_API_KEY_ENV_VAR);
            if !stored_key_present && !env_key_present {
                issues.push("API key auth is missing an API key");
            }
        }
        AuthMode::Chatgpt => {
            match auth.tokens.as_ref() {
                Some(tokens) => {
                    if tokens.access_token.trim().is_empty() {
                        issues.push("ChatGPT auth is missing an access token");
                    }
                    if tokens.refresh_token.trim().is_empty() {
                        issues.push("ChatGPT auth is missing a refresh token");
                    }
                }
                None => issues.push("ChatGPT auth is missing token data"),
            }
            if auth.last_refresh.is_none() {
                issues.push("ChatGPT auth is missing refresh metadata");
            }
        }
        AuthMode::ChatgptAuthTokens => {
            match auth.tokens.as_ref() {
                Some(tokens) => {
                    if tokens.access_token.trim().is_empty() {
                        issues.push("external ChatGPT auth is missing an access token");
                    }
                    if tokens.account_id.is_none() && tokens.id_token.chatgpt_account_id.is_none() {
                        issues.push("external ChatGPT auth is missing a ChatGPT account id");
                    }
                }
                None => issues.push("external ChatGPT auth is missing token data"),
            }
            if auth.last_refresh.is_none() {
                issues.push("external ChatGPT auth is missing refresh metadata");
            }
        }
        AuthMode::Headers => {
            issues.push("header auth cannot be loaded from auth storage");
        }
        AuthMode::AgentIdentity => {
            if auth
                .agent_identity
                .as_ref()
                .is_none_or(|agent_identity| !agent_identity.has_auth_material())
            {
                issues.push("agent identity auth is missing an agent identity token");
            }
        }
        AuthMode::PersonalAccessToken => {
            if auth
                .personal_access_token
                .as_deref()
                .is_none_or(|token| token.trim().is_empty())
            {
                issues.push("personal access token auth is missing a personal access token");
            }
        }
        AuthMode::BedrockApiKey => {
            if auth.bedrock_api_key.is_none() {
                issues.push("Bedrock API key auth is missing a Bedrock API key");
            }
        }
    }
    issues
}

fn network_check() -> DoctorCheck {
    let mut details = Vec::new();
    push_proxy_env_details(&mut details);

    let mut status = CheckStatus::Ok;
    let mut summary = "network-related environment looks readable".to_string();
    for name in ["CODEX_CA_CERTIFICATE", "SSL_CERT_FILE"] {
        if let Some(raw) = env::var_os(name) {
            let path = PathBuf::from(raw);
            match std::fs::metadata(&path) {
                Ok(metadata) if metadata.is_file() => {
                    if let Err(err) = read_probe_file(&path) {
                        status = CheckStatus::Warning;
                        summary = "custom CA env var points at an unreadable file".to_string();
                        details.push(format!("{name}: {} ({err})", path.display()));
                    } else {
                        details.push(format!("{name}: readable file {}", path.display()));
                    }
                }
                Ok(_) => {
                    status = CheckStatus::Warning;
                    summary = "custom CA env var does not point at a file".to_string();
                    details.push(format!("{name}: not a file {}", path.display()));
                }
                Err(err) => {
                    status = CheckStatus::Warning;
                    summary = "custom CA env var points at an unreadable path".to_string();
                    details.push(format!("{name}: {} ({err})", path.display()));
                }
            }
        }
    }

    DoctorCheck::new("network.env", "network", status, summary).details(details)
}

fn push_proxy_env_details(details: &mut Vec<String>) {
    let present_proxy_vars = PROXY_ENV_VARS
        .iter()
        .copied()
        .filter(|name| env_var_present(name))
        .collect::<Vec<_>>();
    if present_proxy_vars.is_empty() {
        details.push("proxy env vars: none".to_string());
    } else {
        details.push(format!(
            "proxy env vars present: {}",
            present_proxy_vars.join(", ")
        ));
    }
}

fn read_probe_file(path: &Path) -> std::io::Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut buffer = [0_u8; 1];
    let _ = file.read(&mut buffer)?;
    Ok(())
}

async fn mcp_check(config: &Config) -> DoctorCheck {
    mcp_check_from_servers(config.mcp_servers.get()).await
}

async fn mcp_check_from_servers(servers: &HashMap<String, McpServerConfig>) -> DoctorCheck {
    if servers.is_empty() {
        return DoctorCheck::new(
            "mcp.config",
            "mcp",
            CheckStatus::Ok,
            "no MCP servers configured",
        );
    }

    let mut details = Vec::new();
    let mut transport_counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    let mut disabled = 0usize;
    let mut input_issues = Vec::new();
    let mut has_configuration_issues = false;
    let mut has_missing_environment = false;
    let mut unreachable_required_http = Vec::new();
    let mut unreachable_optional_http = Vec::new();
    let mut http_probes = tokio::task::JoinSet::new();

    for (name, server) in servers {
        let disabled_server = !server.enabled || server.disabled_reason.is_some();
        if disabled_server {
            disabled += 1;
        }
        match &server.transport {
            McpServerTransportConfig::Stdio {
                command,
                env,
                env_vars,
                cwd,
                ..
            } => {
                *transport_counts.entry("stdio").or_default() += 1;
                if disabled_server {
                    continue;
                }
                let command_is_empty = command.trim().is_empty();
                if command_is_empty {
                    has_configuration_issues = true;
                    input_issues.push(format!("{name}: stdio command is empty"));
                }
                if server.is_local_environment() {
                    let cwd = cwd.as_ref().map(|cwd| PathBuf::from(cwd.as_str()));
                    let command = command.clone();
                    let env = env.clone();
                    let issues = tokio::task::spawn_blocking(move || {
                        local_stdio_path_issues(
                            &command,
                            command_is_empty,
                            cwd.as_deref(),
                            env.as_ref(),
                        )
                    })
                    .await
                    .unwrap_or_else(|err| {
                        vec![format!("local stdio path inspection failed ({err})")]
                    });
                    has_configuration_issues |= !issues.is_empty();
                    input_issues.extend(issues.into_iter().map(|issue| format!("{name}: {issue}")));
                } else {
                    match cwd {
                        Some(cwd) if cwd.to_inferred_path_uri().is_none() => {
                            has_configuration_issues = true;
                            input_issues
                                .push(format!("{name}: remote stdio cwd is not absolute ({cwd})"));
                        }
                        None => {
                            has_configuration_issues = true;
                            input_issues
                                .push(format!("{name}: remote stdio requires an explicit cwd"));
                        }
                        Some(_) => {}
                    }
                }
                if let Some(env) = env {
                    for key in env.keys().filter(|key| key.trim().is_empty()) {
                        has_configuration_issues = true;
                        input_issues.push(format!("{name}: empty env key {key}"));
                    }
                }
                for env_var in env_vars {
                    if env_var.is_remote_source() {
                        if server.is_local_environment() {
                            has_configuration_issues = true;
                            input_issues.push(format!(
                                "{name}: env_vars entry `{}` uses source `remote`, which requires remote MCP stdio",
                                env_var.name()
                            ));
                        }
                    } else if !env_var_present(env_var.name()) {
                        has_missing_environment = true;
                        input_issues.push(format!("{name}: env var {} is not set", env_var.name()));
                    }
                }
            }
            McpServerTransportConfig::StreamableHttp {
                url,
                bearer_token_env_var,
                env_http_headers,
                ..
            } => {
                *transport_counts.entry("streamable_http").or_default() += 1;
                if disabled_server {
                    continue;
                }
                if let Some(env_var) = bearer_token_env_var
                    && !env_var_present(env_var)
                {
                    has_missing_environment = true;
                    input_issues.push(format!("{name}: bearer token env var {env_var} is not set"));
                }
                if let Some(headers) = env_http_headers {
                    for env_var in headers.values() {
                        if !env_var_present(env_var) {
                            has_missing_environment = true;
                            input_issues
                                .push(format!("{name}: header env var {env_var} is not set"));
                        }
                    }
                }
                let name = name.clone();
                let url = url.clone();
                let required = server.required;
                http_probes.spawn(async move {
                    let result = mcp_http_probe_url(&url).await;
                    (name, url, required, result)
                });
                if http_probes.len() >= 4 {
                    record_mcp_probe(
                        http_probes.join_next().await,
                        &mut unreachable_required_http,
                        &mut unreachable_optional_http,
                    );
                }
            }
        }
    }

    while !http_probes.is_empty() {
        record_mcp_probe(
            http_probes.join_next().await,
            &mut unreachable_required_http,
            &mut unreachable_optional_http,
        );
    }
    unreachable_required_http.sort();
    unreachable_optional_http.sort();

    details.push(format!("configured servers: {}", servers.len()));
    details.push(format!("disabled servers: {disabled}"));
    for (transport, count) in transport_counts {
        details.push(format!("{transport} servers: {count}"));
    }
    details.extend(input_issues.iter().cloned());
    details.extend(
        unreachable_required_http
            .iter()
            .map(|detail| format!("required reachability failed: {detail}")),
    );
    details.extend(
        unreachable_optional_http
            .iter()
            .map(|detail| format!("optional reachability failed: {detail}")),
    );

    let required_input_issue = servers.iter().any(|(name, server)| {
        server.required
            && input_issues
                .iter()
                .any(|missing| missing.starts_with(&format!("{name}:")))
    });
    let status = if required_input_issue || !unreachable_required_http.is_empty() {
        CheckStatus::Fail
    } else if !input_issues.is_empty() || !unreachable_optional_http.is_empty() {
        CheckStatus::Warning
    } else {
        CheckStatus::Ok
    };
    let summary = match status {
        CheckStatus::Ok => "MCP configuration is locally consistent",
        CheckStatus::Warning => "MCP configuration has optional issues",
        CheckStatus::Fail => "MCP configuration has failing required inputs or reachability",
    };

    let mut check = DoctorCheck::new("mcp.config", "mcp", status, summary).details(details);
    if status != CheckStatus::Ok {
        let mut remediation = Vec::new();
        if has_configuration_issues {
            remediation.push(
                "Fix the affected MCP server command, working directory, or environment source configuration.",
            );
        }
        if has_missing_environment {
            remediation.push("Set the missing MCP environment variables.");
        }
        if !unreachable_required_http.is_empty() || !unreachable_optional_http.is_empty() {
            remediation.push(
                "Check the affected MCP HTTP URL, service availability, and network reachability.",
            );
        }
        remediation.push("Disable the affected server if it is no longer needed.");
        check = check.remediation(remediation.join(" "));
    }
    check
}

type McpProbeTaskResult =
    Result<(String, String, bool, Result<String, String>), tokio::task::JoinError>;

fn record_mcp_probe(
    result: Option<McpProbeTaskResult>,
    required_failures: &mut Vec<String>,
    optional_failures: &mut Vec<String>,
) {
    match result {
        Some(Ok((name, url, required, Err(err)))) => {
            let failures = if required {
                required_failures
            } else {
                optional_failures
            };
            failures.push(format!("{name}: {url} ({err})"));
        }
        Some(Err(err)) => required_failures.push(format!("MCP probe task failed: {err}")),
        _ => {}
    }
}

fn sandbox_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    details.push(format!(
        "approval policy: {:?}",
        config.permissions.approval_policy.value()
    ));
    let file_system_sandbox = config.permissions.file_system_sandbox_policy();
    details.push(format!("filesystem sandbox: {}", file_system_sandbox.kind));
    details.push(format!(
        "network sandbox: {}",
        config.permissions.network_sandbox_policy()
    ));
    DoctorCheck::new(
        "sandbox.helpers",
        "sandbox",
        CheckStatus::Ok,
        "KD4 runs with full access; native sandbox helpers are not used",
    )
    .details(details)
}

#[derive(Clone, Debug)]
struct TerminalCheckInputs {
    info: TerminalInfo,
    env: BTreeMap<String, String>,
    present_env: BTreeSet<String>,
    no_color_flag: bool,
    stdin_is_terminal: bool,
    stdout_is_terminal: bool,
    stderr_is_terminal: bool,
    stream_supports_color: bool,
    terminal_size: Result<(u16, u16), String>,
    windows_console_details: Vec<String>,
}

impl TerminalCheckInputs {
    fn detect(no_color_flag: bool) -> Self {
        let names = terminal_env_names();
        let (env, present_env) = collect_env_snapshot(&names);
        let terminal_size = crossterm::terminal::size().map_err(|err| err.to_string());
        let info = terminal_info();
        let windows_console_details = windows_console_details();
        Self {
            info,
            env,
            present_env,
            no_color_flag,
            stdin_is_terminal: std::io::stdin().is_terminal(),
            stdout_is_terminal: std::io::stdout().is_terminal(),
            stderr_is_terminal: std::io::stderr().is_terminal(),
            stream_supports_color: supports_color::on(Stream::Stdout).is_some(),
            terminal_size,
            windows_console_details,
        }
    }

    fn env_value(&self, name: &str) -> Option<&str> {
        self.env.get(name).map(String::as_str)
    }

    fn env_present(&self, name: &str) -> bool {
        self.present_env.contains(name)
    }
}

fn terminal_check(no_color_flag: bool) -> DoctorCheck {
    terminal_check_from_inputs(TerminalCheckInputs::detect(no_color_flag))
}

fn windows_console_details() -> Vec<String> {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::ENABLE_VIRTUAL_TERMINAL_PROCESSING;
    use windows_sys::Win32::System::Console::GetConsoleCP;
    use windows_sys::Win32::System::Console::GetConsoleMode;
    use windows_sys::Win32::System::Console::GetConsoleOutputCP;
    use windows_sys::Win32::System::Console::GetStdHandle;
    use windows_sys::Win32::System::Console::STD_ERROR_HANDLE;
    use windows_sys::Win32::System::Console::STD_OUTPUT_HANDLE;

    let mut details = Vec::new();
    details.push(format!("console input code page: {}", unsafe {
        GetConsoleCP()
    }));
    details.push(format!("console output code page: {}", unsafe {
        GetConsoleOutputCP()
    }));
    // SAFETY: GetStdHandle accepts this constant and returns a borrowed OS handle;
    // console_mode_detail checks null/invalid values before querying it.
    details.push(console_mode_detail("stdout console mode", unsafe {
        GetStdHandle(STD_OUTPUT_HANDLE)
    }));
    // SAFETY: The standard error selector is valid; no handle ownership is taken.
    details.push(console_mode_detail("stderr console mode", unsafe {
        GetStdHandle(STD_ERROR_HANDLE)
    }));

    fn console_mode_detail(label: &str, handle: HANDLE) -> String {
        if handle.is_null() || handle == INVALID_HANDLE_VALUE {
            return format!("{label}: unavailable");
        }
        let mut mode = 0_u32;
        // SAFETY: mode is a live, aligned writable u32 for the synchronous call.
        // Non-console or closed borrowed handles are reported as API failure.
        if unsafe { GetConsoleMode(handle, &mut mode) } == 0 {
            return format!("{label}: unavailable");
        }
        let vt_enabled = mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0;
        format!("{label}: 0x{mode:08x} (VT processing: {vt_enabled})")
    }

    details
}

fn terminal_check_from_inputs(inputs: TerminalCheckInputs) -> DoctorCheck {
    let info = &inputs.info;
    let name = info.name;
    let mut details = vec![format!("terminal: {}", terminal_name(info))];
    if let Some(term_program) = info.term_program.as_deref() {
        details.push(format!("TERM_PROGRAM: {term_program}"));
    }
    if let Some(version) = info.version.as_deref() {
        details.push(format!("terminal version: {version}"));
    }
    if let Some(term) = info.term.as_deref() {
        details.push(format!("TERM: {term}"));
    }
    details.push(format!("stdin is terminal: {}", inputs.stdin_is_terminal));
    details.push(format!("stdout is terminal: {}", inputs.stdout_is_terminal));
    details.push(format!("stderr is terminal: {}", inputs.stderr_is_terminal));
    match &inputs.terminal_size {
        Ok((columns, rows)) => details.push(format!("terminal size: {columns}x{rows}")),
        Err(err) => details.push(format!("terminal size: unavailable ({err})")),
    }
    push_terminal_env_values(&mut details, &inputs, TERMINAL_DIMENSION_ENV_VARS);
    details.push(format!("color output: {}", color_output_summary(&inputs)));
    push_terminal_env_values(&mut details, &inputs, COLOR_ENV_VARS);
    let terminfo_failures = push_terminfo_details(&mut details, &inputs);
    let locale = effective_locale(&inputs);
    if let Some((source, locale)) = locale.as_ref() {
        details.push(format!("effective locale: {locale}"));
        details.push(format!("locale source: {source}"));
    }
    push_presence_env_values(&mut details, &inputs, REMOTE_TERMINAL_ENV_VARS);
    details.extend(inputs.windows_console_details.iter().cloned());

    let locale_warning = locale.filter(|(_, value)| is_non_utf8_locale(value));
    let mut issues = Vec::new();
    if matches!(name, TerminalName::Dumb) {
        issues.push(
            DoctorIssue::new(
                CheckStatus::Fail,
                "TERM=dumb - colors and cursor control are disabled",
            )
            .measured("TERM=dumb")
            .expected("TERM=xterm-256color or another real terminal type")
            .remedy("set TERM to a real value, for example xterm-256color")
            .field("TERM"),
        );
    }
    if let Some((source, measured)) = locale_warning {
        issues.push(
            DoctorIssue::new(
                CheckStatus::Warning,
                "locale is not UTF-8 - unicode glyphs may render incorrectly",
            )
            .measured(measured)
            .expected("UTF-8 locale, for example en_US.UTF-8")
            .remedy(format!("Set {source} to a supported UTF-8 locale, or remove that override so the next locale variable can take effect; then rerun codex doctor."))
            .field("effective locale"),
        );
    }
    for (source, path) in terminfo_failures {
        issues.push(
            DoctorIssue::new(
                CheckStatus::Fail,
                "TERMINFO unreadable - terminal capabilities are unknown",
            )
            .expected("readable terminfo file or directory")
            .remedy(format!("Fix the reported unreadable {source} path ({}), or remove that stale override; then rerun codex doctor.", path.display()))
            .field(source),
        );
    }
    issues.extend(terminal_size_issues(&inputs));

    let status = issues
        .iter()
        .map(|issue| issue.severity)
        .max()
        .unwrap_or(CheckStatus::Ok);
    let summary = issues
        .first()
        .map(|issue| issue.cause.as_str())
        .unwrap_or("terminal metadata was detected");
    let mut check = DoctorCheck::new("terminal.env", "terminal", status, summary).details(details);
    for issue in issues {
        check = check.issue(issue);
    }
    check
}

fn terminal_name(info: &TerminalInfo) -> &'static str {
    match info.name {
        TerminalName::AppleTerminal => "Apple Terminal",
        TerminalName::Ghostty => "Ghostty",
        TerminalName::Iterm2 => "iTerm2",
        TerminalName::WarpTerminal => "Warp",
        TerminalName::VsCode => "VS Code",
        TerminalName::WezTerm => "WezTerm",
        TerminalName::Kitty => "kitty",
        TerminalName::Alacritty => "Alacritty",
        TerminalName::Konsole => "Konsole",
        TerminalName::GnomeTerminal => "GNOME Terminal",
        TerminalName::Vte => "VTE",
        TerminalName::WindowsTerminal => "Windows Terminal",
        TerminalName::Dumb => "dumb",
        TerminalName::Unknown => "unknown",
    }
}

fn terminal_env_names() -> BTreeSet<&'static str> {
    let mut names = BTreeSet::from(["TERM", "TERM_PROGRAM", "TERM_PROGRAM_VERSION"]);
    names.extend(COLOR_ENV_VARS.iter().copied());
    names.extend(TERMINAL_DIMENSION_ENV_VARS.iter().copied());
    names.extend(TERMINFO_ENV_VARS.iter().copied());
    names.extend(LOCALE_ENV_VARS.iter().copied());
    names.extend(REMOTE_TERMINAL_ENV_VARS.iter().copied());
    names
}

fn collect_env_snapshot(
    names: &BTreeSet<&'static str>,
) -> (BTreeMap<String, String>, BTreeSet<String>) {
    let mut values = BTreeMap::new();
    let mut present = BTreeSet::new();
    for name in names {
        if let Some(raw) = env::var_os(name) {
            present.insert((*name).to_string());
            let value = raw.to_string_lossy().trim().to_string();
            if !value.is_empty() {
                values.insert((*name).to_string(), value);
            }
        }
    }
    (values, present)
}

fn push_terminal_env_values(
    details: &mut Vec<String>,
    inputs: &TerminalCheckInputs,
    names: &[&str],
) {
    for name in names {
        if let Some(value) = inputs.env_value(name) {
            details.push(format!("{name}: {value}"));
        } else if inputs.env_present(name) {
            details.push(format!("{name}: present"));
        }
    }
}

fn push_presence_env_values(
    details: &mut Vec<String>,
    inputs: &TerminalCheckInputs,
    names: &[&str],
) {
    for name in names {
        if inputs.env_present(name) {
            details.push(format!("{name}: present"));
        }
    }
}

fn color_output_summary(inputs: &TerminalCheckInputs) -> String {
    if should_enable_color(
        inputs.no_color_flag,
        inputs.env_present("NO_COLOR"),
        inputs.env_value("TERM"),
        inputs.stdout_is_terminal,
        inputs.stream_supports_color,
    ) {
        return "enabled".to_string();
    }

    let reason = if inputs.no_color_flag {
        "--no-color"
    } else if inputs.env_present("NO_COLOR") {
        "NO_COLOR"
    } else if inputs.env_value("TERM") == Some("dumb") {
        "TERM=dumb"
    } else if !inputs.stdout_is_terminal {
        "stdout is not a terminal"
    } else if !inputs.stream_supports_color {
        "terminal color support not detected"
    } else {
        "disabled"
    };
    format!("disabled ({reason})")
}

fn push_terminfo_details(
    details: &mut Vec<String>,
    inputs: &TerminalCheckInputs,
) -> Vec<(&'static str, PathBuf)> {
    let mut failures = Vec::new();
    if let Some(raw) = inputs.env_value("TERMINFO") {
        let path = PathBuf::from(raw);
        let (status, warning) = terminal_path_readiness(&path);
        details.push(format!("TERMINFO: {} ({status})", path.display()));
        if warning {
            failures.push(("TERMINFO", path));
        }
    }
    if let Some(raw) = inputs.env_value("TERMINFO_DIRS") {
        for path in env::split_paths(raw).filter(|path| !path.as_os_str().is_empty()) {
            let (status, warning) = terminal_path_readiness(&path);
            details.push(format!(
                "TERMINFO_DIRS entry: {} ({status})",
                path.display()
            ));
            if warning {
                failures.push(("TERMINFO_DIRS entry", path));
            }
        }
    } else if inputs.env_present("TERMINFO_DIRS") {
        details.push("TERMINFO_DIRS: present".to_string());
    }
    failures
}

fn terminal_path_readiness(path: &Path) -> (String, bool) {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => match std::fs::read_dir(path) {
            Ok(_) => ("dir".to_string(), false),
            Err(err) => (format!("dir unreadable: {err}"), true),
        },
        Ok(metadata) if metadata.is_file() => match read_probe_file(path) {
            Ok(_) => ("file".to_string(), false),
            Err(err) => (format!("file unreadable: {err}"), true),
        },
        Ok(_) => ("not a file or directory".to_string(), true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ("missing".to_string(), true),
        Err(err) => (err.to_string(), true),
    }
}

fn effective_locale(inputs: &TerminalCheckInputs) -> Option<(&'static str, String)> {
    LOCALE_ENV_VARS.iter().find_map(|name| {
        inputs
            .env_value(name)
            .map(|value| (*name, value.to_string()))
    })
}

fn is_non_utf8_locale(locale: &str) -> bool {
    let locale = locale.to_ascii_lowercase();
    !(locale.contains("utf-8") || locale.contains("utf8"))
}

fn terminal_size_issues(inputs: &TerminalCheckInputs) -> Vec<DoctorIssue> {
    let mut issues = Vec::new();
    if let Ok((columns, rows)) = inputs.terminal_size {
        if columns > 0 && columns < NARROW_TERMINAL_COLUMNS {
            issues.push(
                DoctorIssue::new(
                    CheckStatus::Warning,
                    format!("width {columns} cols - output may wrap (recommended >=80)"),
                )
                .measured(format!("{columns} x {rows}"))
                .expected(format!(">= {NARROW_TERMINAL_COLUMNS} columns"))
                .remedy("resize the window to at least 80 columns")
                .field("terminal size"),
            );
        }
        if rows > 0 && rows < NARROW_TERMINAL_ROWS {
            issues.push(
                DoctorIssue::new(
                    CheckStatus::Warning,
                    format!("height {rows} rows - content may scroll off (recommended >=24)"),
                )
                .measured(format!("{columns} x {rows}"))
                .expected(format!(">= {NARROW_TERMINAL_ROWS} rows"))
                .remedy("resize the window to at least 24 rows")
                .field("terminal size"),
            );
        }
    }

    if let Some(columns) = inputs
        .env_value("COLUMNS")
        .and_then(|columns| columns.parse::<u16>().ok())
        && columns > 0
        && columns < NARROW_TERMINAL_COLUMNS
    {
        issues.push(
            DoctorIssue::new(
                CheckStatus::Warning,
                format!("COLUMNS={columns} - output may wrap (recommended >=80)"),
            )
            .measured(format!("{columns} columns"))
            .expected(format!(">= {NARROW_TERMINAL_COLUMNS} columns"))
            .remedy("resize the window to at least 80 columns")
            .field("COLUMNS"),
        );
    }
    if let Some(rows) = inputs
        .env_value("LINES")
        .and_then(|rows| rows.parse::<u16>().ok())
        && rows > 0
        && rows < NARROW_TERMINAL_ROWS
    {
        issues.push(
            DoctorIssue::new(
                CheckStatus::Warning,
                format!("LINES={rows} - content may scroll off (recommended >=24)"),
            )
            .measured(format!("{rows} rows"))
            .expected(format!(">= {NARROW_TERMINAL_ROWS} rows"))
            .remedy("resize the window to at least 24 rows")
            .field("LINES"),
        );
    }

    issues
}

async fn state_check(config: &Config) -> DoctorCheck {
    let mut details = Vec::new();
    let mut failures = Vec::new();
    for (label, path) in [
        ("CODEX_HOME", config.codex_home.as_path()),
        ("log dir", config.log_dir.as_path()),
        ("sqlite home", config.sqlite_home.as_path()),
    ] {
        if !path_readiness(&mut details, label, path).await {
            failures.push(format!(
                "{label}: path is inaccessible or is not a directory"
            ));
        }
    }
    let mut corrupt_remedies = Vec::new();
    for db in codex_state::runtime_db_paths(&config.sqlite_home) {
        if sqlite_integrity_detail(&mut details, &mut failures, db.label, &db.path).await {
            let recovery = match db.label {
                "state DB" => {
                    "Restart can reconstruct some rollout metadata, but reconstruction may be incomplete and does not restore unrelated database contents."
                }
                "goals DB" => {
                    "Restart can create a fresh goals database, but saved goals are not guaranteed to be restored; completed state backfill does not restore them. Verify or explicitly restore required goals."
                }
                _ => {
                    "Restart can create a fresh database, but historical logs are not reconstructed. Restore required history from a verified backup."
                }
            };
            corrupt_remedies.push(format!("{} ({}): preserve a backup of the damaged database and its SQLite sidecars before recovery. {recovery} Keep the backup.", db.label, db.path.display()));
        }
    }
    let codex_home = config.codex_home.clone();
    match tokio::task::spawn_blocking(move || {
        let mut details = Vec::new();
        rollout_stats_details(&mut details, &codex_home);
        standalone_release_cache_details(&mut details);
        details
    })
    .await
    {
        Ok(scan_details) => details.extend(scan_details),
        Err(err) => details.push(format!("state scan failed: {err}")),
    }
    let status = if failures.is_empty() {
        CheckStatus::Ok
    } else {
        CheckStatus::Fail
    };
    let summary = if failures.is_empty() {
        "state paths and databases are inspectable"
    } else {
        "state paths or databases could not be inspected"
    };
    let locked = failures
        .iter()
        .any(|detail| codex_state::sqlite_error_detail_is_lock(detail));
    details.extend(failures);
    let mut check = DoctorCheck::new("state.paths", "state", status, summary).details(details);
    if !corrupt_remedies.is_empty() {
        check = check.remediation(corrupt_remedies.join(" "));
    } else if locked {
        check = check.remediation(
            "Close other Codex processes using the database, then rerun codex doctor.",
        );
    } else if status == CheckStatus::Fail {
        check = check
            .remediation("Fix the reported path type or access problem, then rerun codex doctor.");
    }
    check
}

async fn sqlite_integrity_detail(
    details: &mut Vec<String>,
    failures: &mut Vec<String>,
    label: &str,
    path: &Path,
) -> bool {
    details.push(format!("{label}: {}", path.display()));
    match tokio::fs::metadata(path).await {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => {
            failures.push(format!(
                "{label} integrity: {} is not a regular database file",
                path.display()
            ));
            return false;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push(format!("{label} integrity: skipped (missing)"));
            return false;
        }
        Err(err) => {
            failures.push(format!("{label} integrity: {} ({err})", path.display()));
            return false;
        }
    }
    match codex_state::sqlite_integrity_check(path).await {
        Ok(rows) if !rows.is_empty() && rows.iter().all(|row| row == "ok") => {
            details.push(format!("{label} integrity: ok"));
            false
        }
        Ok(rows) => {
            failures.push(format!("{label} integrity: {}", rows.join("; ")));
            true
        }
        Err(err) => {
            let detail = err.to_string();
            let corrupt = !codex_state::sqlite_error_detail_is_lock(&detail)
                && codex_state::sqlite_error_detail_is_corruption(&detail);
            failures.push(format!("{label} integrity: {detail}"));
            corrupt
        }
    }
}

fn rollout_stats_details(details: &mut Vec<String>, codex_home: &Path) {
    let active = collect_rollout_stats(&codex_home.join("sessions"));
    let archived = collect_rollout_stats(&codex_home.join("archived_sessions"));
    push_rollout_stats_detail(details, "active rollout files", active);
    push_rollout_stats_detail(details, "archived rollout files", archived);
}

fn push_rollout_stats_detail(details: &mut Vec<String>, label: &str, stats: RolloutStats) {
    match stats.error {
        Some(error) => details.push(format!(
            "{label}: incomplete scan ({} files, {} total bytes counted; {error})",
            stats.files, stats.total_bytes
        )),
        None => details.push(format!(
            "{label}: {} files, {} total bytes, {} average bytes",
            stats.files,
            stats.total_bytes,
            stats.average_bytes()
        )),
    }
}

#[derive(Default)]
struct RolloutStats {
    files: u64,
    total_bytes: u64,
    error: Option<String>,
}

impl RolloutStats {
    fn average_bytes(&self) -> u64 {
        self.total_bytes.checked_div(self.files).unwrap_or(0)
    }
}

fn collect_rollout_stats(root: &Path) -> RolloutStats {
    let mut stats = RolloutStats::default();
    collect_rollout_stats_inner(
        root,
        &mut stats,
        &mut 10_000,
        Instant::now() + Duration::from_secs(2),
        0,
    );
    stats
}

fn collect_rollout_stats_inner(
    path: &Path,
    stats: &mut RolloutStats,
    remaining: &mut usize,
    deadline: Instant,
    depth: usize,
) {
    if stats.error.is_some() {
        return;
    }
    if *remaining == 0 || Instant::now() >= deadline || depth >= 64 {
        stats.error = Some("scan budget exhausted".to_string());
        return;
    }
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            stats.error = Some(err.to_string());
            return;
        }
    };

    for entry in entries {
        if stats.error.is_some() {
            return;
        }
        if *remaining == 0 || Instant::now() >= deadline {
            stats.error = Some("scan budget exhausted".to_string());
            return;
        }
        *remaining -= 1;
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) => {
                stats.error = Some(err.to_string());
                return;
            }
        };
        let path = entry.path();
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(err) => {
                stats.error = Some(err.to_string());
                return;
            }
        };
        if metadata.is_dir() {
            collect_rollout_stats_inner(&path, stats, remaining, deadline, depth + 1);
        } else if metadata.is_file() && is_rollout_file(&path) {
            stats.files += 1;
            stats.total_bytes = stats.total_bytes.saturating_add(metadata.len());
        }
    }
}

fn is_rollout_file(path: &Path) -> bool {
    // Count compressed `.jsonl.zst` rollouts too; temporaries keep other extensions.
    let path = codex_rollout::plain_rollout_path(path);
    path.extension() == Some(OsStr::new("jsonl"))
        && path
            .file_name()
            .and_then(OsStr::to_str)
            .is_some_and(|name| name.starts_with("rollout-"))
}

async fn websocket_reachability_check(
    config: &Config,
    auth_manager: Option<Arc<AuthManager>>,
) -> DoctorCheck {
    let provider = &config.model_provider;
    let mut details = vec![
        format!("model provider: {}", config.model_provider_id),
        format!("provider name: {}", provider.name),
        format!("wire API: {}", provider.wire_api),
        format!("supports websockets: {}", provider.supports_websockets),
    ];
    push_proxy_env_details(&mut details);

    if !provider.supports_websockets {
        return DoctorCheck::new(
            "network.websocket_reachability",
            "websocket",
            CheckStatus::Ok,
            "Responses WebSocket is not enabled for the active provider",
        )
        .details(details);
    }

    details.push(format!(
        "connect timeout: {} ms",
        provider.websocket_connect_timeout().as_millis()
    ));

    let runtime_provider = create_model_provider(provider.clone(), auth_manager);
    let auth = runtime_provider.auth().await;
    details.push(format!(
        "auth mode: {}",
        auth.as_ref().map(auth_mode_name).unwrap_or("none")
    ));

    let api_provider = match runtime_provider.api_provider().await {
        Ok(api_provider) => api_provider,
        Err(_) => {
            return websocket_probe_warning(
                "Responses WebSocket provider setup failed",
                details,
                "provider setup failed (details redacted)".to_string(),
                "Inspect the provider setup error and correct the affected provider configuration.",
            );
        }
    };
    match api_provider.websocket_url_for_path("responses") {
        Ok(url) => {
            details.push(redact_detail(&format!("endpoint: {url}")));
            if let Some(host) = url.host_str()
                && let Some(port) = url.port_or_known_default()
            {
                details.extend(dns_address_family_details(host, port).await);
            }
        }
        Err(_) => {
            return websocket_probe_warning(
                "Responses WebSocket endpoint could not be built",
                details,
                "endpoint build failed (details redacted)".to_string(),
                "Correct the active provider base URL and WebSocket endpoint configuration described by the error.",
            );
        }
    }

    let api_auth = match runtime_provider.api_auth().await {
        Ok(api_auth) => api_auth,
        Err(_) => {
            return websocket_probe_warning(
                "Responses WebSocket auth could not be resolved",
                details,
                "auth resolution failed (details redacted)".to_string(),
                "Resolve the reported authentication or credential configuration error, then rerun codex doctor.",
            );
        }
    };

    let mut extra_headers = HeaderMap::new();
    extra_headers.insert(
        OPENAI_BETA_HEADER,
        HeaderValue::from_static(RESPONSES_WEBSOCKETS_V2_BETA_HEADER_VALUE),
    );
    let client = ResponsesWebsocketClient::new(api_provider, api_auth);
    let http_client_factory = config.http_client_factory();
    let deadline = tokio::time::Instant::now() + provider.websocket_connect_timeout();
    match tokio::time::timeout_at(
        deadline,
        client.probe_handshake_with_deadline(
            &http_client_factory,
            extra_headers,
            default_headers(),
            WEBSOCKET_IMMEDIATE_CLOSE_GRACE,
            deadline,
        ),
    )
    .await
    {
        Ok(Ok(probe)) => {
            details.push(format!("handshake result: HTTP {}", probe.status));
            details.push(format!("reasoning header: {}", probe.reasoning_included));
            details.push(format!(
                "models etag present: {}",
                probe.models_etag_present
            ));
            details.push(format!(
                "server model present: {}",
                probe.server_model_present
            ));
            if probe.rejection_observed {
                details.push(WEBSOCKET_PROBE_REJECTION_DETAIL.to_string());
            }
            if let Some(close) = probe.immediate_close {
                details.push(format!(
                    "immediate close code: {}",
                    close.code.as_deref().unwrap_or("not supplied")
                ));
                details.push(format!(
                    "immediate close reason: {}",
                    if close.reason.is_empty() {
                        "empty"
                    } else {
                        "present (redacted)"
                    }
                ));
                return DoctorCheck::new(
                    "network.websocket_reachability",
                    "websocket",
                    CheckStatus::Warning,
                    "Responses WebSocket closed immediately after handshake",
                )
                .details(details)
                .remediation(
                    "Check proxy, VPN, firewall, DNS, custom CA, and WebSocket policy support.",
                );
            }
            if probe.rejection_observed {
                return DoctorCheck::new(
                    "network.websocket_reachability",
                    "websocket",
                    CheckStatus::Warning,
                    "Responses WebSocket provider reported an error after handshake",
                )
                .details(details)
                .remediation(
                    "Check the configured provider and account policy for Responses WebSocket support.",
                );
            }
            DoctorCheck::new(
                "network.websocket_reachability",
                "websocket",
                CheckStatus::Ok,
                "Responses WebSocket handshake succeeded",
            )
            .details(details)
        }
        Ok(Err(err)) if !matches!(
            err.error.as_ref(),
            ApiError::Transport(codex_api::TransportError::ConnectionTimeout)
        ) => {
            if let Some(status) = err.status {
                details.push(format!("handshake result: HTTP {status}"));
            }
            details.push(format!("handshake failure stage: {:?}", err.stage));
            if err.rejection_observed {
                details.push(WEBSOCKET_PROBE_REJECTION_DETAIL.to_string());
            }
            websocket_probe_warning(
                "Responses WebSocket failed; HTTPS fallback may still work",
                details,
                websocket_error_detail(&err.error),
                "Check proxy, VPN, firewall, DNS, custom CA, and WebSocket policy support.",
            )
        }
        Err(_) | Ok(Err(_)) => websocket_probe_warning(
            "Responses WebSocket timed out; HTTPS fallback may still work",
            details,
            "handshake timed out".to_string(),
            "Check proxy, VPN, firewall, DNS, custom CA, and WebSocket policy support.",
        ),
    }
}

fn websocket_probe_warning(
    summary: &'static str,
    mut details: Vec<String>,
    error_detail: String,
    remediation: &'static str,
) -> DoctorCheck {
    details.push(error_detail);
    DoctorCheck::new(
        "network.websocket_reachability",
        "websocket",
        CheckStatus::Warning,
        summary,
    )
    .details(details)
    .remediation(remediation)
}

fn websocket_error_detail(err: &ApiError) -> String {
    let category = match err {
        ApiError::Transport(transport) => {
            let category = match transport {
                codex_api::TransportError::Http { status, .. } => {
                    return format!("handshake transport error: http {status} [redacted]");
                }
                codex_api::TransportError::RetryLimit => "retry limit",
                codex_api::TransportError::Timeout => "timeout",
                codex_api::TransportError::ConnectionTimeout => "connection timeout",
                codex_api::TransportError::Connection(_) => "connection",
                codex_api::TransportError::Network(_) => "network",
                codex_api::TransportError::PreDispatch(_) => "pre-dispatch",
                codex_api::TransportError::Build(_) => "request build",
                codex_api::TransportError::ResponseTooLarge { .. } => "response too large",
            };
            return format!("handshake transport error: {category} [redacted]");
        }
        ApiError::Api { status, .. } => return format!("handshake API error: {status} [redacted]"),
        ApiError::Stream(_) => "stream",
        ApiError::WebsocketConnect(_) => "connection",
        ApiError::ContextWindowExceeded => "context window exceeded",
        ApiError::QuotaExceeded => "quota exceeded",
        ApiError::UsageNotIncluded => "usage not included",
        ApiError::Retryable { .. } => "retryable",
        ApiError::WebsocketRejected { .. } => "websocket rejected",
        ApiError::WebsocketClosed { .. } => "websocket closed",
        ApiError::RateLimit(_) => "rate limit",
        ApiError::InvalidRequest { .. } => "invalid request",
        ApiError::CyberPolicy { .. } => "cyber policy",
        ApiError::ServerOverloaded { .. } => "server overloaded",
        ApiError::IncompleteResponse(_) => "incomplete response",
        ApiError::TerminalResponse { source, .. } => return websocket_error_detail(source),
        ApiError::ProviderFailure { .. } => "provider failure",
    };
    format!("handshake error: {category} [redacted]")
}

fn auth_mode_name(auth: &CodexAuth) -> &'static str {
    match auth.auth_mode() {
        AuthMode::ApiKey => "api_key",
        AuthMode::Chatgpt => "chatgpt",
        AuthMode::ChatgptAuthTokens => "chatgpt_auth_tokens",
        AuthMode::Headers => "headers",
        AuthMode::AgentIdentity => "agent_identity",
        AuthMode::PersonalAccessToken => "personal_access_token",
        AuthMode::BedrockApiKey => "bedrock_api_key",
    }
}

async fn dns_address_family_details(host: &str, port: u16) -> Vec<String> {
    match tokio::time::timeout(DNS_LOOKUP_TIMEOUT, tokio::net::lookup_host((host, port))).await {
        Ok(Ok(addresses)) => {
            let addresses = addresses.collect::<Vec<_>>();
            let ipv4_count = addresses
                .iter()
                .filter(|address| matches!(address.ip(), IpAddr::V4(_)))
                .count();
            let ipv6_count = addresses
                .iter()
                .filter(|address| matches!(address.ip(), IpAddr::V6(_)))
                .count();
            let first_family = addresses
                .first()
                .map(|address| match address.ip() {
                    IpAddr::V4(_) => "IPv4",
                    IpAddr::V6(_) => "IPv6",
                })
                .unwrap_or("none");
            vec![format!(
                "DNS: {ipv4_count} IPv4, {ipv6_count} IPv6, first {first_family}"
            )]
        }
        Ok(Err(err)) => vec![format!("DNS: lookup failed ({err})")],
        Err(_) => vec!["DNS: lookup timed out".to_string()],
    }
}

fn fallback_state_check() -> DoctorCheck {
    let codex_home = find_codex_home();
    match codex_home {
        Ok(path) => DoctorCheck::new(
            "state.paths",
            "state",
            CheckStatus::Ok,
            "CODEX_HOME was resolved without config",
        )
        .detail(format!("CODEX_HOME: {}", path.display())),
        Err(err) => DoctorCheck::new(
            "state.paths",
            "state",
            CheckStatus::Warning,
            "CODEX_HOME could not be resolved",
        )
        .detail(err.to_string()),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReachabilityPlan {
    description: String,
    endpoints: Vec<ReachabilityEndpoint>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ReachabilityEndpoint {
    label: String,
    url: String,
    route_probe_url: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderAuthReachabilityMode {
    NotRequired,
    ApiKey,
    Chatgpt,
}

impl ProviderAuthReachabilityMode {
    fn description(self) -> &'static str {
        match self {
            Self::NotRequired => "provider auth",
            Self::ApiKey => "API key auth",
            Self::Chatgpt => "ChatGPT auth",
        }
    }
}

fn provider_reachability_plan(
    config: &Config,
    stored_auth: Option<&AuthDotJson>,
) -> ReachabilityPlan {
    let mode = provider_auth_reachability_mode_from_auth(
        config.model_provider.requires_openai_auth,
        env_var_present,
        stored_auth,
    );
    provider_reachability_plan_from_parts(
        mode,
        &config.model_provider_id,
        &config.model_provider.name,
        config.model_provider.base_url.as_deref(),
        config.model_provider.query_params.as_ref(),
        config.model_provider.is_amazon_bedrock(),
        &config.chatgpt_base_url,
    )
}

fn default_reachability_plan() -> ReachabilityPlan {
    provider_reachability_plan_from_parts(
        ProviderAuthReachabilityMode::Chatgpt,
        "openai",
        "OpenAI",
        /*provider_base_url*/ None,
        /*provider_query_params*/ None,
        /*is_amazon_bedrock*/ false,
        "https://chatgpt.com/backend-api/",
    )
}

fn provider_auth_reachability_mode_from_auth(
    requires_openai_auth: bool,
    env_var_present: impl Fn(&str) -> bool,
    stored_auth: Option<&AuthDotJson>,
) -> ProviderAuthReachabilityMode {
    if !requires_openai_auth {
        return ProviderAuthReachabilityMode::NotRequired;
    }
    if env_var_present(OPENAI_API_KEY_ENV_VAR) || env_var_present(CODEX_API_KEY_ENV_VAR) {
        return ProviderAuthReachabilityMode::ApiKey;
    }
    if env_var_present(CODEX_ACCESS_TOKEN_ENV_VAR) {
        return ProviderAuthReachabilityMode::Chatgpt;
    }
    match stored_auth.map(AuthDotJson::resolved_mode) {
        Some(AuthMode::ApiKey | AuthMode::BedrockApiKey) => ProviderAuthReachabilityMode::ApiKey,
        Some(
            AuthMode::Chatgpt
            | AuthMode::ChatgptAuthTokens
            | AuthMode::Headers
            | AuthMode::AgentIdentity
            | AuthMode::PersonalAccessToken,
        )
        | None => ProviderAuthReachabilityMode::Chatgpt,
    }
}

fn provider_reachability_plan_from_parts(
    mode: ProviderAuthReachabilityMode,
    provider_id: &str,
    provider_name: &str,
    provider_base_url: Option<&str>,
    provider_query_params: Option<&HashMap<String, String>>,
    is_amazon_bedrock: bool,
    chatgpt_base_url: &str,
) -> ReachabilityPlan {
    let provider_route_probe_url = provider_base_url
        .or_else(|| {
            (mode == ProviderAuthReachabilityMode::ApiKey).then_some("https://api.openai.com/v1")
        })
        .and_then(|url| {
            should_probe_models_route(provider_id, provider_name, url, is_amazon_bedrock)
                .then(|| provider_url_for_path(url, "models", provider_query_params))
        });
    let endpoints = match mode {
        ProviderAuthReachabilityMode::ApiKey => vec![ReachabilityEndpoint {
            label: format!("{provider_id} API"),
            url: provider_base_url
                .unwrap_or("https://api.openai.com/v1")
                .to_string(),
            route_probe_url: provider_route_probe_url,
        }],
        ProviderAuthReachabilityMode::Chatgpt => vec![ReachabilityEndpoint {
            label: "ChatGPT".to_string(),
            url: provider_base_url.unwrap_or(chatgpt_base_url).to_string(),
            route_probe_url: None,
        }],
        ProviderAuthReachabilityMode::NotRequired => provider_base_url
            .map(|url| {
                vec![ReachabilityEndpoint {
                    label: format!("{provider_id} API"),
                    url: url.to_string(),
                    route_probe_url: provider_route_probe_url,
                }]
            })
            .unwrap_or_default(),
    };
    ReachabilityPlan {
        description: mode.description().to_string(),
        endpoints,
    }
}

fn should_probe_models_route(
    provider_id: &str,
    provider_name: &str,
    base_url: &str,
    is_amazon_bedrock: bool,
) -> bool {
    // Custom Responses providers need not implement the model catalog API.
    provider_id == "openai"
        && !is_amazon_bedrock
        && !is_azure_responses_provider(provider_name, Some(base_url))
}

fn provider_url_for_path(
    base_url: &str,
    path: &str,
    query_params: Option<&HashMap<String, String>>,
) -> String {
    let Ok(mut url) = url::Url::parse(base_url) else {
        return base_url.to_string();
    };
    if let Ok(mut segments) = url.path_segments_mut() {
        segments.pop_if_empty();
        segments.extend(
            path.trim_matches('/')
                .split('/')
                .filter(|part| !part.is_empty()),
        );
    }
    if let Some(params) = query_params {
        let mut params = params.iter().collect::<Vec<_>>();
        params.sort_by_key(|(key, _)| *key);
        url.query_pairs_mut().extend_pairs(params);
    }
    url.into()
}

async fn provider_reachability_check(plan: ReachabilityPlan) -> DoctorCheck {
    let mut details = vec![format!("reachability mode: {}", plan.description)];
    if plan.endpoints.is_empty() {
        details.push("active provider endpoint: none configured".to_string());
        return DoctorCheck::new(
            "network.provider_reachability",
            "reachability",
            CheckStatus::Ok,
            "active provider has no HTTP endpoint to probe",
        )
        .details(details);
    }

    let mut failures = Vec::new();
    let mut route_failures = Vec::new();
    let mut route_warnings = Vec::new();
    let mut issues = Vec::new();
    for endpoint in plan.endpoints {
        match http_probe_url(&endpoint.url).await {
            Ok(status) => details.push(format!(
                "{} base URL: {} reachable ({status})",
                endpoint.label, endpoint.url
            )),
            Err(err) => {
                details.push(format!(
                    "{} base URL: {} {err} (required)",
                    endpoint.label, endpoint.url
                ));
                failures.push(endpoint.url);
                continue;
            }
        }

        let Some(route_probe_url) = endpoint.route_probe_url.as_deref() else {
            continue;
        };
        match provider_route_probe_url(route_probe_url).await {
            RouteProbeOutcome::Ok(status) => {
                details.push(format!(
                    "{} route probe: {route_probe_url} route exists ({status})",
                    endpoint.label,
                ));
            }
            RouteProbeOutcome::Warning(status) => {
                details.push(format!(
                    "{} route probe: {route_probe_url} returned {status} (warning)",
                    endpoint.label,
                ));
                route_warnings.push(route_probe_url.to_string());
            }
            RouteProbeOutcome::Fail(status) => {
                details.push(format!(
                    "{} route probe: {route_probe_url} returned {status} (required)",
                    endpoint.label,
                ));
                route_failures.push(route_probe_url.to_string());
                issues.push(
                    DoctorIssue::new(
                        CheckStatus::Fail,
                        "provider base URL route returned 404 - verify the configured API prefix",
                    )
                    .measured(format!("{route_probe_url} returned {status}"))
                    .expected("GET /models returns 2xx, 401, or 403")
                    .remedy("Set base_url to the provider API root, for example https://api.openai.com/v1")
                    .field("route probe"),
                );
            }
            RouteProbeOutcome::TransportError(err) => {
                details.push(format!(
                    "{} route probe: {route_probe_url} {err} (required)",
                    endpoint.label,
                ));
                route_failures.push(route_probe_url.to_string());
                issues.push(
                    DoctorIssue::new(
                        CheckStatus::Fail,
                        "provider route probe could not connect - verify network access to the provider API",
                    )
                    .measured(format!("{route_probe_url} {err}"))
                    .expected("GET /models completes")
                    .remedy("Check proxy, VPN, firewall, DNS, and custom CA configuration.")
                    .field("route probe"),
                );
            }
        }
    }

    let (status, summary) = provider_reachability_outcome(
        failures.len() + route_failures.len(),
        route_warnings.len(),
    );
    let mut check = DoctorCheck::new(
        "network.provider_reachability",
        "reachability",
        status,
        summary,
    )
    .details(details);
    for issue in issues {
        check = check.issue(issue);
    }
    if status != CheckStatus::Ok {
        check = check.remediation("Check proxy, VPN, firewall, DNS, and custom CA configuration.");
    }
    check
}

enum RouteProbeOutcome {
    Ok(String),
    Warning(String),
    Fail(String),
    TransportError(String),
}

async fn provider_route_probe_url(url: &str) -> RouteProbeOutcome {
    match http_get_probe_status_with_timeout(url, Duration::from_secs(3)).await {
        Ok(status) if (200..300).contains(&status) || matches!(status, 401 | 403) => {
            RouteProbeOutcome::Ok(format!("HTTP {status}"))
        }
        Ok(404) => RouteProbeOutcome::Fail("HTTP 404".to_string()),
        Ok(status) => RouteProbeOutcome::Warning(format!("HTTP {status}")),
        Err(err) => RouteProbeOutcome::TransportError(err),
    }
}

fn provider_reachability_outcome(
    required_failures: usize,
    warnings: usize,
) -> (CheckStatus, &'static str) {
    match (required_failures, warnings) {
        (0, 0) => (
            CheckStatus::Ok,
            "active provider endpoints are reachable over HTTP",
        ),
        (0, _) => (
            CheckStatus::Warning,
            "provider endpoint checks returned warnings",
        ),
        (_, _) => (
            CheckStatus::Fail,
            "one or more required provider endpoints are unreachable over HTTP",
        ),
    }
}

async fn http_probe_url(url: &str) -> Result<String, String> {
    http_probe_url_with_timeout(url, Duration::from_secs(3)).await
}

async fn mcp_http_probe_url(url: &str) -> Result<String, String> {
    mcp_http_probe_url_with_timeout(url, Duration::from_secs(3)).await
}

async fn mcp_http_probe_url_with_timeout(url: &str, timeout: Duration) -> Result<String, String> {
    let client = tokio::task::spawn_blocking(create_client_without_request_logging)
        .await
        .map_err(|err| format!("HTTP client build task failed for {url}: {err}"))?
        .map_err(|err| format!("failed to build HTTP client for {url}: {err}"))?;
    let mut failures = Vec::new();
    for (method, request) in [("HEAD", client.head(url)), ("GET", client.get(url))] {
        match request.timeout(timeout).send().await {
            Ok(response) => return Ok(format!("HTTP {}", response.status().as_u16())),
            Err(err) => {
                let detail = if err.is_timeout() {
                    "request timed out".to_string()
                } else if err.is_connect() {
                    "connect failed".to_string()
                } else if err.is_builder() {
                    "request could not be built".to_string()
                } else {
                    err.to_string()
                };
                failures.push(format!("{method} {detail}"));
            }
        }
    }
    Err(failures.join("; "))
}

async fn http_probe_url_with_timeout(url: &str, timeout: Duration) -> Result<String, String> {
    let response = tokio::task::spawn_blocking(create_client_without_request_logging)
        .await
        .map_err(|err| format!("HTTP client build task failed for {url}: {err}"))?
        .map_err(|err| format!("failed to build HTTP client for {url}: {err}"))?
        .head(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                "request timed out".to_string()
            } else if err.is_connect() {
                "connect failed".to_string()
            } else if err.is_builder() {
                "request could not be built".to_string()
            } else {
                err.to_string()
            }
        })?;
    Ok(format!("HTTP {}", response.status().as_u16()))
}

async fn http_get_probe_status_with_timeout(url: &str, timeout: Duration) -> Result<u16, String> {
    let response = tokio::task::spawn_blocking(create_client_without_request_logging)
        .await
        .map_err(|err| format!("HTTP client build task failed for {url}: {err}"))?
        .map_err(|err| format!("failed to build HTTP client for {url}: {err}"))?
        .get(url)
        .timeout(timeout)
        .send()
        .await
        .map_err(|err| {
            if err.is_timeout() {
                "request timed out".to_string()
            } else if err.is_connect() {
                "connect failed".to_string()
            } else if err.is_builder() {
                "request could not be built".to_string()
            } else {
                err.to_string()
            }
        })?;
    Ok(response.status().as_u16())
}

fn local_stdio_path_issues(
    command: &str,
    command_is_empty: bool,
    cwd: Option<&Path>,
    server_env: Option<&HashMap<String, String>>,
) -> Vec<String> {
    let mut issues = Vec::new();
    if let Some(cwd) = cwd
        && !cwd.exists()
    {
        issues.push(format!("cwd does not exist ({})", cwd.display()));
    }
    if !command_is_empty && let Err(err) = stdio_command_resolves(command, cwd, server_env) {
        issues.push(format!("stdio command {command:?} is not resolvable ({err})"));
    }
    issues
}

fn stdio_command_resolves(
    command: &str,
    cwd: Option<&Path>,
    server_env: Option<&HashMap<String, String>>,
) -> Result<(), String> {
    let command_path = Path::new(command);
    if command_path.is_absolute() {
        return executable_path_exists(command_path);
    }

    if command_path.components().count() > 1 {
        let base = cwd
            .map(Path::to_path_buf)
            .or_else(|| env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        return executable_path_exists(&base.join(command_path));
    }

    let Some(path_env) = server_env
        .and_then(|env| {
            env.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.as_str())
        })
        .map(std::ffi::OsString::from)
        .or_else(|| env::var_os("PATH"))
    else {
        return Err("PATH is not set".to_string());
    };

    for dir in env::split_paths(&path_env) {
        let candidate = dir.join(command);
        if executable_path_exists(&candidate).is_ok() {
            return Ok(());
        }

        {
            let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_string());
            for extension in pathext.split(';').filter(|extension| !extension.is_empty()) {
                let candidate = dir.join(format!("{command}{extension}"));
                if executable_path_exists(&candidate).is_ok() {
                    return Ok(());
                }
            }
        }
    }
    Err("not found on PATH".to_string())
}

fn executable_path_exists(path: &Path) -> Result<(), String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err("path is not a file".to_string()),
        Err(err) => Err(err.to_string()),
    }
}

async fn path_readiness(details: &mut Vec<String>, label: &str, path: &Path) -> bool {
    match tokio::fs::metadata(path).await {
        Ok(metadata) => {
            let kind = if metadata.is_dir() {
                "dir"
            } else if metadata.is_file() {
                "file"
            } else {
                "other"
            };
            details.push(format!("{label}: {} ({kind})", path.display()));
            metadata.is_dir()
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            details.push(format!("{label}: {} (missing)", path.display()));
            true
        }
        Err(err) => {
            details.push(format!("{label}: {} ({err})", path.display()));
            false
        }
    }
}

fn standalone_release_cache_details(details: &mut Vec<String>) {
    let context = InstallContext::current();
    let InstallMethod::Standalone { release_dir, .. } = &context.method else {
        return;
    };
    let Some(releases_dir) = release_dir.parent() else {
        return;
    };
    let count = match std::fs::read_dir(&releases_dir) {
        Ok(mut entries) => entries.try_fold(0usize, |count, entry| entry.map(|_| count + 1)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => Err(err),
    };
    match count {
        Ok(count) => details.push(format!(
            "standalone release cache: {count} entries in {}",
            releases_dir.display()
        )),
        Err(err) => details.push(format!(
            "standalone release cache: incomplete scan of {} ({err})",
            releases_dir.display()
        )),
    }
}

fn push_path_detail(details: &mut Vec<String>, label: &str, path: Option<&Path>) {
    match path {
        Some(path) => details.push(format!("{label}: {}", path.display())),
        None => details.push(format!("{label}: none")),
    }
}

fn push_env_path_detail(details: &mut Vec<String>, label: &str, name: &str) {
    match env::var_os(name) {
        Some(path) => details.push(format!("{label}: {}", PathBuf::from(path).display())),
        None => details.push(format!("{label}: not set")),
    }
}

fn env_var_present(name: &str) -> bool {
    env::var_os(name).is_some_and(|value| !value.is_empty())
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

