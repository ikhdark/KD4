//! Explicit, read-only collection of one ChatGPT task or account usage observation.

use crate::RootOptions;
use crate::loader_overrides_for_profile;
use anyhow::Context as _;
use codex_backend_client::AccountUsageCapture;
use codex_backend_client::Client;
use codex_backend_client::TaskUsageThread;
use codex_backend_client::UsageCaptureDiagnostics;
use codex_backend_client::UsageCaptureMode;
use codex_core::config::ConfigBuilder;
use codex_http_client::is_allowed_chatgpt_host;
use codex_login::AuthManager;
use codex_login::default_client::get_codex_user_agent;
use codex_model_provider::auth_provider_from_auth_manager;
use codex_protocol::account::PlanType;
use codex_utils_cli::CliConfigOverrides;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest as _;
use sha2::Sha256;
use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;

const REQUEST_FILE_UNREADABLE: &str = "Could not read the task usage request file.";
const REQUEST_FILE_NOT_REGULAR: &str = "Expected a regular task usage request file.";
const BACKEND_CONFIG_INVALID: &str = "Invalid task usage backend configuration.";

const MAX_REQUEST_FILE_BYTES: u64 = 1024 * 1024;
const COLLECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(super) enum UsageDiagnostic {
    JsonTransport,
    ThreadUsageControl,
}

#[derive(Debug, clap::Args)]
pub(super) struct AccountProbeArgs {
    /// Read exactly one consumer account-report route without starting inference.
    #[arg(long, value_enum, conflicts_with_all = ["request_json", "weekly_window", "plan_limit_history"])]
    account_probe: Option<AccountProbe>,
    /// First UTC day (inclusive) for a daily usage probe.
    #[arg(long, requires = "account_probe")]
    probe_start_date: Option<String>,
    /// Last UTC day (inclusive) for a daily usage probe.
    #[arg(long, requires = "account_probe")]
    probe_end_date: Option<String>,
    /// One completed thread for a thread-estimate probe.
    #[arg(long, requires = "account_probe")]
    probe_thread_id: Option<String>,
    /// The completed turn to read from that thread.
    #[arg(long, requires = "account_probe")]
    probe_turn_id: Option<String>,
    /// Compare the pricing-chooser representation of the usage route.
    #[arg(long, requires = "account_probe")]
    pricing_chooser: bool,
    /// Refuse dispatch unless this matches the account_scope in a prior receipt.
    #[arg(long)]
    expected_account_scope: Option<String>,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum AccountProbe {
    Daily,
    CreditEvents,
    Profile,
    ThreadEstimate,
    RateLimits,
}

#[derive(Serialize)]
#[serde(tag = "probe", rename_all = "snake_case")]
enum AccountProbeRequest {
    Daily { start_date: String, end_date: String },
    CreditEvents,
    Profile,
    ThreadEstimate { thread_id: String, turn_id: String },
    RateLimits { pricing_chooser: bool },
}

impl AccountProbeArgs {
    fn request(&self) -> anyhow::Result<Option<AccountProbeRequest>> {
        let dates = self.probe_start_date.is_some() || self.probe_end_date.is_some();
        let ids = self.probe_thread_id.is_some() || self.probe_turn_id.is_some();
        let request = match self.account_probe {
            None => return Ok(None),
            Some(AccountProbe::Daily) if !ids && !self.pricing_chooser => {
                AccountProbeRequest::Daily {
                    start_date: self.probe_start_date.clone().context("Daily probes require --probe-start-date.")?,
                    end_date: self.probe_end_date.clone().context("Daily probes require --probe-end-date.")?,
                }
            }
            Some(AccountProbe::ThreadEstimate) if !dates && !self.pricing_chooser => {
                AccountProbeRequest::ThreadEstimate {
                    thread_id: self.probe_thread_id.clone().context("Thread-estimate probes require --probe-thread-id.")?,
                    turn_id: self.probe_turn_id.clone().context("Thread-estimate probes require --probe-turn-id.")?,
                }
            }
            Some(AccountProbe::CreditEvents) if !dates && !ids && !self.pricing_chooser => AccountProbeRequest::CreditEvents,
            Some(AccountProbe::Profile) if !dates && !ids && !self.pricing_chooser => AccountProbeRequest::Profile,
            Some(AccountProbe::RateLimits) if !dates && !ids => AccountProbeRequest::RateLimits {
                pricing_chooser: self.pricing_chooser,
            },
            _ => anyhow::bail!("Probe dates, identifiers, and --pricing-chooser are only accepted for their matching account probe."),
        };
        Ok(Some(request))
    }
}

impl AccountProbeRequest {
    fn capture(&self) -> AccountUsageCapture<'_> {
        match self {
            Self::Daily { start_date, end_date } => AccountUsageCapture::Daily { start_date, end_date },
            Self::CreditEvents => AccountUsageCapture::CreditEvents,
            Self::Profile => AccountUsageCapture::Profile,
            Self::ThreadEstimate { thread_id, turn_id } => AccountUsageCapture::ThreadEstimate { thread_id, turn_id },
            Self::RateLimits { pricing_chooser } => AccountUsageCapture::RateLimits { pricing_chooser: *pricing_chooser },
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TaskUsageRequest {
    threads: Vec<TaskUsageThread>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum TaskUsageOutcome {
    Response,
    Error,
}

#[derive(Serialize)]
struct TaskUsageReceipt {
    schema_version: u8,
    account_scope: String,
    #[serde(serialize_with = "serialize_plan_type")]
    plan_type: PlanType,
    collected_at_unix_ms: u128,
    elapsed_ms: u128,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<TaskUsageRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    account_probe: Option<AccountProbeRequest>,
    outcome: TaskUsageOutcome,
    http_status: Option<u16>,
    response: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<UsageCaptureDiagnostics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    weekly_windows: Option<Vec<WeeklyWindow>>,
}

#[derive(Serialize)]
struct WeeklyWindow {
    limit_id: String,
    window_minutes: i64,
    resets_at: i64,
    used_percent: f64,
}

fn serialize_plan_type<S: serde::Serializer>(
    plan: impl std::borrow::Borrow<PlanType>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    match plan.borrow() {
        PlanType::ProLite => serializer.serialize_str("pro_lite"),
        PlanType::ProMax => serializer.serialize_str("pro_max"),
        other => other.serialize(serializer),
    }
}

pub(super) async fn run(
    request_json: Option<PathBuf>,
    diagnostic: Option<UsageDiagnostic>,
    plan_limit_history: bool,
    account: AccountProbeArgs,
    config_overrides: CliConfigOverrides,
    root: &RootOptions,
) -> anyhow::Result<()> {
    let started = Instant::now();
    let account_probe = account.request()?;
    let expected_account_scope = account.expected_account_scope;
    let observation = tokio::time::timeout(COLLECT_TIMEOUT, async {
        let request = match request_json {
            Some(path) => {
                let path = root.cwd.as_ref().map_or_else(|| path.clone(), |cwd| cwd.join(&path));
                Some(tokio::task::spawn_blocking(move || read_request(&path))
                    .await
                    .map_err(|_| anyhow::anyhow!("{REQUEST_FILE_UNREADABLE}"))??)
            }
            None => None,
        };
        let cli_overrides = config_overrides
            .parse_overrides()
            .map_err(|_| anyhow::anyhow!("Invalid task usage configuration override."))?;
        let loader_overrides =
            loader_overrides_for_profile(root.config_profile_v2.as_ref())
                .await
                .map_err(|_| anyhow::anyhow!("Could not resolve the task usage profile."))?;
        let config = ConfigBuilder::default()
            .cli_overrides(cli_overrides)
            .loader_overrides(loader_overrides)
            .fallback_cwd(root.cwd.clone())
            .strict_config(root.strict_config)
            .build()
            .await
            .map_err(|_| anyhow::anyhow!("Could not load the task usage configuration."))?;

        anyhow::ensure!(
            config.openai_base_url.is_none(),
            "Task usage collection requires a ChatGPT-backed configuration."
        );
        let backend = chatgpt_backend_scope(&config.chatgpt_base_url)?;
        let auth_manager = AuthManager::shared_from_config(&config).await;
        auth_manager
            .check_auth_load()
            .map_err(|_| anyhow::anyhow!("Could not load task usage authentication."))?;
        // Do not refresh, recover, or change the stored login for a measurement.
        let auth = auth_manager
            .auth_cached()
            .context("Task usage collection requires a signed-in ChatGPT account.")?;
        let account = auth
            .get_account_id()
            .filter(|id| !id.is_empty())
            .context("The ChatGPT account does not expose a stable account identity.")?;
        let user = auth
            .get_chatgpt_user_id()
            .filter(|id| !id.is_empty())
            .context("The ChatGPT account does not expose a stable user identity.")?;
        let plan_type = auth
            .account_plan_type()
            .context("The ChatGPT account does not expose a plan type.")?;
        // This is the consumer usage route. Fetching managed cloud policy for
        // workspace accounts would require a separate authenticated request.
        anyhow::ensure!(
            plan_type != PlanType::Unknown && !plan_type.is_workspace_account(),
            "Task usage collection requires a known consumer ChatGPT plan."
        );
        let scope = account_scope(&backend, &account, &user);
        anyhow::ensure!(
            expected_account_scope.as_ref().is_none_or(|expected| expected == &scope),
            "The selected account does not match --expected-account-scope; no usage request was sent."
        );
        let client = Client::new_for_usage_diagnostics(
            &config.chatgpt_base_url,
            config.http_client_factory(),
        )
        .with_user_agent(get_codex_user_agent())
        .with_auth_provider(auth_provider_from_auth_manager(auth_manager, &auth));
        let mut weekly_windows = None;
        let capture = if let Some(request) = &request {
            let mode = match diagnostic {
                None => UsageCaptureMode::TaskStream,
                Some(UsageDiagnostic::JsonTransport) => UsageCaptureMode::TaskJson,
                Some(UsageDiagnostic::ThreadUsageControl) => UsageCaptureMode::ThreadUsageControl,
            };
            Some(client.capture_task_usage(&request.threads, mode).await
                .map_err(|_| anyhow::anyhow!("Could not prepare the requested task usage read. Check the request and active backend."))?)
        } else if plan_limit_history {
            Some(client.capture_plan_limit_history().await
                .map_err(|_| anyhow::anyhow!("Could not prepare the allowance history read."))?)
        } else if let Some(probe) = &account_probe {
            Some(client.capture_account_usage(probe.capture()).await
                .map_err(|_| anyhow::anyhow!("Could not prepare the account usage probe. Check the dates, IDs, and active backend."))?)
        } else {
            let snapshot = client.get_rate_limits_with_reset_credits().await
                .map_err(|_| anyhow::anyhow!("Unable to read the current account window."))?;
            anyhow::ensure!(
                snapshot.account_id.as_deref().is_none_or(|id| id == account)
                    && snapshot.user_id.as_deref().is_none_or(|id| id == user),
                "The account snapshot identity differs from the selected account."
            );
            let mut windows = Vec::new();
            for bucket in snapshot.rate_limits {
                let Some(limit_id) = bucket.limit_id else { continue };
                for window in [bucket.primary, bucket.secondary].into_iter().flatten() {
                    if let (Some(10080), Some(resets_at)) = (window.window_minutes, window.resets_at) {
                        anyhow::ensure!(
                            bucket.plan_type.is_none_or(|plan| plan == plan_type) && window.used_percent.is_finite(),
                            "The weekly snapshot is inconsistent with the selected account plan."
                        );
                        windows.push(WeeklyWindow {
                            limit_id: limit_id.clone(), window_minutes: 10080,
                            resets_at, used_percent: window.used_percent,
                        });
                    }
                }
            }
            weekly_windows = Some(windows);
            None
        };
        let (status, response, diagnostics) = match capture {
            Some((status, body, diagnostics)) => {
                (status.map(|status| status.as_u16()), body, Some(diagnostics))
            }
            None => (None, None, None),
        };

        Ok::<_, anyhow::Error>((scope, plan_type, request, status, response, diagnostics, weekly_windows))
    })
    .await
    .map_err(|_| anyhow::anyhow!("Task usage collection exceeded its time limit."))??;
    let (account_scope, plan_type, request, status, response, diagnostics, weekly_windows) = observation;
    let collected_at_unix_ms = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .context("System clock precedes the Unix epoch.")?
        .as_millis();
    let receipt = TaskUsageReceipt {
        schema_version: 1,
        account_scope,
        plan_type,
        collected_at_unix_ms,
        elapsed_ms: started.elapsed().as_millis(),
        request,
        account_probe,
        outcome: if response.is_some() || weekly_windows.is_some() {
            TaskUsageOutcome::Response
        } else {
            TaskUsageOutcome::Error
        },
        http_status: status,
        response,
        diagnostics,
        weekly_windows,
    };
    out_println!("{}", serde_json::to_string(&receipt)?)?;
    Ok(())
}

fn read_request(path: &Path) -> anyhow::Result<TaskUsageRequest> {
    let file_error = |_| anyhow::anyhow!("{REQUEST_FILE_UNREADABLE}");
    let metadata = path.metadata().map_err(file_error)?;
    anyhow::ensure!(
        metadata.is_file(),
        "{REQUEST_FILE_NOT_REGULAR}"
    );
    let file = File::open(path).map_err(file_error)?;
    anyhow::ensure!(
        file.metadata().map_err(file_error)?.is_file(),
        "{REQUEST_FILE_NOT_REGULAR}"
    );
    let mut data = Vec::new();
    file.take(MAX_REQUEST_FILE_BYTES + 1)
        .read_to_end(&mut data)
        .map_err(file_error)?;
    anyhow::ensure!(
        data.len() as u64 <= MAX_REQUEST_FILE_BYTES,
        "Task usage request file exceeds 1 MiB."
    );
    serde_json::from_slice(&data).map_err(|_| anyhow::anyhow!("Invalid task usage request JSON."))
}

fn chatgpt_backend_scope(base: &str) -> anyhow::Result<String> {
    let backend = codex_backend_client::backend_request_url(base, "")
        .map_err(|_| anyhow::anyhow!("{BACKEND_CONFIG_INVALID}"))?;
    let url = url::Url::parse(&backend)
        .map_err(|_| anyhow::anyhow!("{BACKEND_CONFIG_INVALID}"))?;
    anyhow::ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.host_str().is_some_and(is_allowed_chatgpt_host),
        "Task usage collection requires a first-party ChatGPT HTTPS backend."
    );
    Ok(backend)
}

fn account_scope(backend: &str, account: &str, user: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codex-task-usage-account-scope-v1\0");
    for value in [backend, account, user] {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value.as_bytes());
    }
    hex::encode(hash.finalize())
}
