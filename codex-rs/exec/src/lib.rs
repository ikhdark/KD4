// - In the default output mode, it is paramount that the only thing written to
//   stdout is the final message (if any).
// - In --json mode, stdout must be valid JSONL, one event per line.
// For both modes, any other output must be written to stderr.
#![recursion_limit = "256"]
#![deny(clippy::print_stdout)]

mod cli;
mod event_processor;
mod event_processor_with_human_output;
pub(crate) mod event_processor_with_jsonl_output;
pub(crate) mod exec_events;
mod output;
mod recovery;
mod strict_output_schema;

pub use cli::Cli;
pub use cli::Command;
pub use cli::ReviewArgs;
use codex_app_server_client::DEFAULT_IN_PROCESS_CHANNEL_CAPACITY;
use codex_app_server_client::EnvironmentManager;
use codex_app_server_client::ExecServerRuntimePaths;
use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_client::InProcessAppServerRequestHandle;
use codex_app_server_client::InProcessClientStartArgs;
use codex_app_server_client::InProcessServerEvent;
use codex_app_server_client::ThreadLifecycleOverrides;
use codex_app_server_client::thread_resume_params_from_config as build_thread_resume_params;
use codex_app_server_client::thread_start_params_from_config as build_thread_start_params;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::JSONRPCErrorError;
use codex_app_server_protocol::McpServerElicitationAction;
use codex_app_server_protocol::McpServerElicitationRequestResponse;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_app_server_protocol::ServerRequest;
use codex_app_server_protocol::SortDirection;
use codex_app_server_protocol::Thread as AppServerThread;
use codex_app_server_protocol::ThreadItem as AppServerThreadItem;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadReadParams;
use codex_app_server_protocol::ThreadReadResponse;
use codex_app_server_protocol::ThreadResumeParams;
use codex_app_server_protocol::ThreadResumeResponse;
use codex_app_server_protocol::ThreadSortKey;
use codex_app_server_protocol::ThreadSourceKind;
use codex_app_server_protocol::ThreadStartParams;
use codex_app_server_protocol::ThreadStartResponse;
use codex_app_server_protocol::ThreadTurnsListParams;
use codex_app_server_protocol::ThreadTurnsListResponse;
use codex_app_server_protocol::ThreadUnsubscribeParams;
use codex_app_server_protocol::ThreadUnsubscribeResponse;
use codex_app_server_protocol::TurnCompletedNotification;
use codex_app_server_protocol::TurnInterruptParams;
use codex_app_server_protocol::TurnInterruptResponse;
use codex_app_server_protocol::TurnItemsView;
use codex_app_server_protocol::TurnStartParams;
use codex_app_server_protocol::TurnStartResponse;
use codex_app_server_protocol::TurnStatus;
use codex_arg0::Arg0DispatchPaths;
use codex_cloud_config::cloud_config_bundle_loader_for_storage;
use codex_config::CloudConfigBundleLoader;
use codex_config::ConfigLoadError;
use codex_config::ConfigLoadOptions;
use codex_config::DEFAULT_CHATGPT_BASE_URL;
use codex_config::LoaderOverrides;
use codex_config::canonicalize_chatgpt_base_url;
use codex_config::format_config_error_with_source;
use codex_core::StateDbHandle;
use codex_core::check_execpolicy_for_warnings;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::ConfigTomlLoadResult;
use codex_core::config::find_codex_home_async;
use codex_core::config::load_config_toml_with_layer_stack;
use codex_core::config::resolve_bootstrap_auth_keyring_backend_kind;
use codex_core::config::resolve_bootstrap_auth_route_config;
use codex_core::config::resolve_oss_provider;
use codex_core::config::resolve_profile_v2_config_path;
use codex_core::find_thread_meta_by_name_str;
use codex_core::format_exec_policy_error_with_source;
use codex_feedback::CodexFeedback;
use codex_git_utils::get_git_repo_root;
use codex_login::AuthConfig;
use codex_login::default_client::set_default_client_residency_requirement;
use codex_login::default_client::set_default_originator;
use codex_login::enforce_login_restrictions;
use codex_model_provider_info::LMSTUDIO_OSS_PROVIDER_ID;
use codex_model_provider_info::OLLAMA_OSS_PROVIDER_ID;
use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_otel::set_parent_from_context;
use codex_otel::traceparent_context_from_env;
use codex_protocol::SessionId;
use codex_protocol::ThreadId;
use codex_protocol::config_types::SandboxMode;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::PermissionProfile;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::SessionConfiguredEvent;
use codex_protocol::protocol::SessionSource;
use codex_protocol::user_input::UserInput;
use codex_utils_absolute_path as path_utils;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_existing_preserving_symlinks;
use codex_utils_cli::SharedCliOptions;
use codex_utils_oss::ensure_oss_provider_ready;
use codex_utils_oss::get_default_model_for_oss_provider;
use event_processor_with_human_output::EventProcessorWithHumanOutput;
pub use event_processor_with_jsonl_output::CodexStatus;
pub use event_processor_with_jsonl_output::CollectedThreadEvents;
pub use event_processor_with_jsonl_output::EventProcessorWithJsonOutput;
pub use exec_events::AgentMessageItem;
pub use exec_events::CodeModeCellItem;
pub use exec_events::CodeModeCellStatus;
pub use exec_events::CodeModeToolCallItem;
pub use exec_events::CollabAgentState;
pub use exec_events::CollabAgentStatus;
pub use exec_events::CollabTool;
pub use exec_events::CollabToolCallItem;
pub use exec_events::CollabToolCallStatus;
pub use exec_events::CommandExecutionItem;
pub use exec_events::CommandExecutionStatus;
pub use exec_events::ErrorItem;
pub use exec_events::FileChangeItem;
pub use exec_events::FileUpdateChange;
pub use exec_events::ItemCompletedEvent;
pub use exec_events::ItemProgress;
pub use exec_events::ItemProgressEvent;
pub use exec_events::ItemStartedEvent;
pub use exec_events::ItemUpdatedEvent;
pub use exec_events::McpToolCallItem;
pub use exec_events::McpToolCallItemError;
pub use exec_events::McpToolCallItemResult;
pub use exec_events::McpToolCallStatus;
pub use exec_events::PatchApplyStatus;
pub use exec_events::PatchChangeKind;
pub use exec_events::PlanItem;
pub use exec_events::ReasoningItem;
pub use exec_events::ThreadErrorEvent;
pub use exec_events::ThreadEvent;
pub use exec_events::ThreadItem as ExecThreadItem;
pub use exec_events::ThreadItemDetails;
pub use exec_events::ThreadStartedEvent;
pub use exec_events::TodoItem;
pub use exec_events::TodoListItem;
pub use exec_events::TurnCompletedEvent;
pub use exec_events::TurnFailedEvent;
pub use exec_events::TurnFailureDisposition;
pub use exec_events::TurnStartedEvent;
pub use exec_events::Usage;
pub use exec_events::WebSearchItem;
use serde_json::Value;
use std::future::Future;
use std::io::IsTerminal;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;
use supports_color::Stream;
use tokio::sync::mpsc;
use tracing::Instrument;
use tracing::error;
use tracing::field;
use tracing::info;
use tracing::info_span;
use tracing::warn;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;
use uuid::Uuid;

use crate::cli::Command as ExecCommand;
use crate::event_processor::EventProcessor;
use crate::event_processor::final_message_candidate;
use crate::output::ExecOutput;

// The exit flush uploads metrics before the process can end, adding the network
// round trip to every run. As for app-server, `[analytics] enabled = true` opts in.
const DEFAULT_ANALYTICS_ENABLED: bool = false;
const EXEC_DEFAULT_LOG_FILTER: &str = "error,opentelemetry_sdk=off,opentelemetry_otlp=off";
/// Desktop publish/restart prompt (`publishLocalCodex`) from the app-server's
/// runtime provenance; exec has no Desktop build to publish.
/// Runtime warnings that ask for a Desktop republish or restart, which exec cannot act on.
const DESKTOP_RUNTIME_WARNING_CODES: [&str; 2] = ["localBuildDirty", "runningBinaryMismatch"];

/// Notifications that only feed streaming `item.progress` records. `--json`
/// consumers get the complete `item.completed` snapshots without them unless
/// they pass `--json-progress`; human output renders them and keeps the stream.
fn json_stream_opt_out_methods(json_mode: bool, json_progress: bool) -> Vec<String> {
    if !json_mode || json_progress {
        return Vec::new();
    }
    [
        "item/agentMessage/delta",
        "item/commandExecution/outputDelta",
        "item/mcpToolCall/progress",
    ]
    .map(str::to_string)
    .to_vec()
}

async fn build_exec_otel_provider(config: &Config) -> Option<codex_otel::OtelProvider> {
    let mut build = std::pin::pin!(codex_core::otel_init::build_provider_async(
        config,
        env!("CARGO_PKG_VERSION"),
        /*service_name_override*/ None,
        DEFAULT_ANALYTICS_ENABLED,
    ));
    // Catch panics from polling the provider, not just from creating its future.
    let result = std::future::poll_fn(|cx| {
        let poll = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            build.as_mut().poll(cx)
        }))?;
        poll.map(Ok::<_, Box<dyn std::any::Any + Send>>)
    })
    .await;
    match result {
        Ok(Ok(otel)) => otel,
        Ok(Err(e)) => {
            eprintln!("Could not create otel exporter: {e}");
            None
        }
        Err(_) => {
            eprintln!("Could not create otel exporter: panicked during initialization");
            None
        }
    }
}

struct InitialOperation {
    items: Vec<UserInput>,
    output_schema: Option<Value>,
    allow_no_prose: bool,
}

enum StdinPromptBehavior {
    /// Read stdin only when there is no positional prompt, which is the legacy
    /// `codex exec` behavior for `codex exec` with piped input.
    RequiredIfPiped,
    /// Always treat stdin as the prompt, used for the explicit `codex exec -`
    /// sentinel and similar forced-stdin call sites.
    Forced,
    /// If stdin is piped alongside a positional prompt, treat stdin as
    /// additional context to append rather than as the primary prompt.
    OptionalAppend,
}

struct RequestIdSequencer {
    next: i64,
}

impl RequestIdSequencer {
    fn new() -> Self {
        Self { next: 1 }
    }

    fn next(&mut self) -> RequestId {
        let id = self.next;
        self.next += 1;
        RequestId::from(id)
    }
}

struct ExecRunArgs {
    arg0_paths: Arg0DispatchPaths,
    cli_overrides: Vec<(String, codex_config::TomlValue)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    command: Option<ExecCommand>,
    config: Config,
    dangerously_bypass_approvals_and_sandbox: bool,
    exec_span: tracing::Span,
    initial_operation: InitialOperation,
    prompt_summary: String,
    json_mode: bool,
    json_progress: bool,
    last_message_file: Option<PathBuf>,
    model_provider: Option<String>,
    oss: bool,
    skip_git_repo_check: bool,
    stderr_with_ansi: bool,
}

fn exec_root_span() -> tracing::Span {
    info_span!(
        "codex.exec",
        otel.kind = "internal",
        thread.id = field::Empty,
        turn.id = field::Empty,
    )
}

fn exec_stderr_env_filter() -> EnvFilter {
    // OTEL export is best-effort; keep exporter self-diagnostics out of
    // headless command output unless the caller opts in with RUST_LOG.
    EnvFilter::try_from_default_env()
        .or_else(|_| EnvFilter::try_new(EXEC_DEFAULT_LOG_FILTER))
        .unwrap_or_else(|_| EnvFilter::new("error"))
}

pub async fn run_main(cli: Cli, arg0_paths: Arg0DispatchPaths) -> anyhow::Result<()> {
    if matches!(cli.command, Some(ExecCommand::Review(_))) {
        anyhow::bail!("review requests are not available through the app-server protocol");
    }
    if let Some(ExecCommand::Resume(args)) = cli.command.as_ref() {
        anyhow::ensure!(!cli.ephemeral, "--ephemeral cannot be used with resume");
        anyhow::ensure!(
            args.last || args.session_id.is_some(),
            "resume requires a session ID or name, or the --last flag"
        );
    }
    if let Err(err) = set_default_originator("codex_exec".to_string()) {
        tracing::warn!(?err, "Failed to set codex exec originator override {err:?}");
    }

    let Cli {
        command,
        strict_config,
        shared,
        skip_git_repo_check,
        ephemeral,
        ignore_user_config,
        ignore_rules,
        color,
        last_message_file,
        json: json_mode,
        json_progress,
        prompt,
        output_schema: output_schema_path,
        allow_no_prose,
        image_paths,
        config_overrides,
    } = cli;
    let shared = shared.into_inner();
    let SharedCliOptions {
        mut images,
        model: model_cli_arg,
        oss,
        oss_provider,
        config_profile_v2,
        sandbox_mode: sandbox_mode_cli_arg,
        dangerously_bypass_approvals_and_sandbox,
        bypass_hook_trust,
        cwd,
        add_dir,
    } = shared;
    images.extend(image_paths);

    // Deterministic input failures must precede configuration, authentication,
    // provider readiness and any persistent session initialization.
    let (initial_operation, prompt_summary) = prepare_initial_operation(
        command.as_ref(),
        prompt,
        images,
        output_schema_path,
        allow_no_prose,
    )
    .await?;

    let stderr_with_ansi = match color {
        cli::Color::Always => true,
        cli::Color::Never => false,
        cli::Color::Auto => supports_color::on_cached(Stream::Stderr).is_some(),
    };
    let sandbox_mode = if dangerously_bypass_approvals_and_sandbox {
        Some(SandboxMode::DangerFullAccess)
    } else {
        sandbox_mode_cli_arg.map(Into::<SandboxMode>::into)
    };

    // Parse `-c` overrides from the CLI.
    let mut cli_kv_overrides = match config_overrides.parse_overrides() {
        Ok(v) => v,
        #[allow(clippy::print_stderr)]
        Err(e) => {
            eprintln!("Error parsing -c overrides: {e}");
            std::process::exit(1);
        }
    };
    // Exec cannot answer request_user_input: the request is rejected below and
    // that interrupts the turn. Do not offer the tool to the model at all.
    cli_kv_overrides.push((
        "tools.experimental_request_user_input.enabled".to_string(),
        codex_config::TomlValue::Boolean(false),
    ));

    let resolved_cwd = cwd.clone();
    let config_cwd = match resolved_cwd.as_deref() {
        Some(path) => {
            AbsolutePathBuf::from_absolute_path(canonicalize_existing_preserving_symlinks(path)?)?
        }
        None => AbsolutePathBuf::current_dir()?,
    };

    // we load config.toml here to determine project state.
    #[allow(clippy::print_stderr)]
    let codex_home = match find_codex_home_async().await {
        Ok(codex_home) => codex_home,
        Err(err) => {
            eprintln!("Error finding codex home: {err}");
            std::process::exit(1);
        }
    };
    let user_config_path = config_profile_v2
        .as_ref()
        .map(|profile_v2| resolve_profile_v2_config_path(&codex_home, profile_v2));
    let loader_overrides = LoaderOverrides {
        user_config_path,
        user_config_profile: config_profile_v2,
        ignore_user_config,
        ignore_user_and_project_exec_policy_rules: ignore_rules,
        ..Default::default()
    };

    let bootstrap_config = load_bootstrap_config_or_exit(
        &codex_home,
        Some(&config_cwd),
        cli_kv_overrides.clone(),
        loader_overrides.clone(),
        strict_config,
        CloudConfigBundleLoader::default(),
    )
    .await;
    let bootstrap_config_toml = &bootstrap_config.config_toml;

    let chatgpt_base_url = canonicalize_chatgpt_base_url(
        bootstrap_config_toml
            .chatgpt_base_url
            .as_deref()
            .unwrap_or(DEFAULT_CHATGPT_BASE_URL),
    );
    let auth_route_config = resolve_bootstrap_auth_route_config(
        bootstrap_config_toml,
        bootstrap_config
            .config_layer_stack
            .requirements()
            .feature_requirements
            .as_ref(),
    )?;
    let cloud_config_bundle = cloud_config_bundle_loader_for_storage(
        codex_home.to_path_buf(),
        /*enable_codex_api_key_env*/ false,
        bootstrap_config_toml
            .cli_auth_credentials_store
            .unwrap_or_default(),
        resolve_bootstrap_auth_keyring_backend_kind(&bootstrap_config)?,
        chatgpt_base_url,
        auth_route_config,
    )
    .await;
    let run_cli_overrides = cli_kv_overrides.clone();
    let run_loader_overrides = loader_overrides.clone();
    let run_cloud_config_bundle = cloud_config_bundle.clone();

    let model_provider = if oss {
        let bootstrap_config_with_cloud_config;
        let config_toml_for_oss = if oss_provider.is_none() {
            // The first load intentionally skips cloud config so we can read
            // auth/base-url settings needed to fetch the bundle. If OSS mode
            // needs a default provider from config, reload with the bundle.
            bootstrap_config_with_cloud_config = load_bootstrap_config_or_exit(
                &codex_home,
                Some(&config_cwd),
                cli_kv_overrides.clone(),
                loader_overrides.clone(),
                strict_config,
                cloud_config_bundle.clone(),
            )
            .await;
            &bootstrap_config_with_cloud_config.config_toml
        } else {
            bootstrap_config_toml
        };

        let resolved = resolve_oss_provider(oss_provider.as_deref(), config_toml_for_oss);

        if let Some(provider) = resolved {
            Some(provider)
        } else {
            return Err(anyhow::anyhow!(
                "No default OSS provider configured. Use --local-provider=provider or set oss_provider to one of: {LMSTUDIO_OSS_PROVIDER_ID}, {OLLAMA_OSS_PROVIDER_ID} in config.toml"
            ));
        }
    } else {
        None // No OSS mode enabled
    };

    // When using `--oss`, let the bootstrapper pick the model based on selected provider
    let model = if let Some(model) = model_cli_arg {
        Some(model)
    } else if oss {
        model_provider
            .as_ref()
            .and_then(|provider_id| get_default_model_for_oss_provider(provider_id))
            .map(std::borrow::ToOwned::to_owned)
    } else {
        None // No model specified, will use the default.
    };

    let overrides = ConfigOverrides {
        model,
        review_model: None,
        // Default to never ask for approvals in headless mode.
        approval_policy: dangerously_bypass_approvals_and_sandbox.then_some(AskForApproval::Never),
        headless_approval_policy: (!dangerously_bypass_approvals_and_sandbox)
            .then_some(AskForApproval::Never),
        sandbox_mode,
        permission_profile: None,
        default_permissions: None,
        cwd: resolved_cwd,
        workspace_roots: None,
        model_provider: model_provider.clone(),
        service_tier: None,
        codex_self_exe: arg0_paths.codex_self_exe.clone(),
        base_instructions: None,
        developer_instructions: None,
        personality: None,
        compact_prompt: None,
        show_raw_agent_reasoning: oss.then_some(true),
        ephemeral: ephemeral.then_some(true),
        bypass_hook_trust: bypass_hook_trust.then_some(true),
        additional_writable_roots: add_dir,
    };

    let build_config = |overrides| {
        ConfigBuilder::default()
            .codex_home(codex_home.to_path_buf())
            .cli_overrides(cli_kv_overrides.clone())
            .harness_overrides(overrides)
            .loader_overrides(loader_overrides.clone())
            .strict_config(strict_config)
            .cloud_config_bundle(cloud_config_bundle.clone())
            .build()
    };
    let config = build_config(overrides).await?;

    #[allow(clippy::print_stderr)]
    match check_execpolicy_for_warnings(&config.config_layer_stack).await {
        Ok(None) => {}
        Ok(Some(err)) | Err(err) => {
            eprintln!(
                "Error loading rules:\n{}",
                format_exec_policy_error_with_source(&err)
            );
            std::process::exit(1);
        }
    }

    set_default_client_residency_requirement(config.enforce_residency.value());

    let auth_route_config = config.auth_route_config();
    if let Err(err) = enforce_login_restrictions(&AuthConfig {
        codex_home: config.codex_home.to_path_buf(),
        auth_credentials_store_mode: config.cli_auth_credentials_store_mode,
        keyring_backend_kind: config.auth_keyring_backend_kind(),
        forced_login_method: config.forced_login_method,
        forced_chatgpt_workspace_id: config.forced_chatgpt_workspace_id.clone(),
        managed_auth_policy: Default::default(),
        chatgpt_base_url: Some(config.chatgpt_base_url.clone()),
        auth_route_config,
    })
    .await
    {
        eprintln!("{err}");
        std::process::exit(1);
    }

    let otel = build_exec_otel_provider(&config).await;
    codex_core::otel_init::record_process_start(otel.as_ref(), "codex_exec");
    codex_core::otel_init::install_sqlite_telemetry(otel.as_ref(), "codex_exec");

    let otel_logger_layer = otel.as_ref().and_then(|o| o.logger_layer());

    let otel_tracing_layer = otel.as_ref().and_then(|o| o.tracing_layer());

    let (trace_writer, trace_stop) = output::TraceWriter::start();
    let fmt_layer = tracing_subscriber::fmt::layer()
        .with_ansi(stderr_with_ansi)
        .with_writer(trace_writer)
        .with_filter(exec_stderr_env_filter());
    let _ = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(otel_tracing_layer)
        .with(otel_logger_layer)
        .try_init();

    let exec_span = exec_root_span();
    if let Some(context) = traceparent_context_from_env() {
        set_parent_from_context(&exec_span, context);
    }
    let turn_result = run_exec_session(ExecRunArgs {
        arg0_paths,
        cli_overrides: run_cli_overrides,
        loader_overrides: run_loader_overrides,
        strict_config,
        cloud_config_bundle: run_cloud_config_bundle,
        command,
        config,
        dangerously_bypass_approvals_and_sandbox,
        exec_span: exec_span.clone(),
        initial_operation,
        prompt_summary,
        json_mode,
        json_progress,
        last_message_file,
        model_provider,
        oss,
        skip_git_repo_check,
        stderr_with_ansi,
    })
    .instrument(exec_span)
    .await;
    if turn_result.as_ref().is_err_and(|error| error.is::<ExecForcedShutdown>()) {
        // A forced session exit must not start a second unbounded observer
        // wait. The runtime still owns any native I/O already admitted.
        let _ = trace_stop.send(());
        return turn_result.map(|_| ());
    }
    // Drain the last attempt and root span before returning or exiting.
    if let Some(otel) = otel {
        let report = otel.shutdown().await;
        if !report.is_complete() {
            warn!(target: "otel_shutdown", ?report, "OpenTelemetry shutdown incomplete");
        }
    }
    let _ = trace_stop.send(());
    if turn_result? {
        std::process::exit(1);
    }
    Ok(())
}

#[allow(clippy::print_stderr)]
async fn load_bootstrap_config_or_exit(
    codex_home: &Path,
    cwd: Option<&AbsolutePathBuf>,
    cli_kv_overrides: Vec<(String, codex_config::TomlValue)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
) -> ConfigTomlLoadResult {
    match load_config_toml_with_layer_stack(
        codex_home,
        cwd,
        cli_kv_overrides,
        ConfigLoadOptions {
            loader_overrides,
            strict_config,
            cloud_config_bundle,
        },
    )
    .await
    {
        Ok(config_toml) => config_toml,
        Err(err) => {
            let config_error = err
                .get_ref()
                .and_then(|err| err.downcast_ref::<ConfigLoadError>())
                .map(ConfigLoadError::config_error);
            if let Some(config_error) = config_error {
                eprintln!(
                    "Error loading config.toml:\n{}",
                    format_config_error_with_source(config_error).await
                );
            } else {
                eprintln!("Error loading config.toml: {err}");
            }
            std::process::exit(1);
        }
    }
}

type PendingInterrupt = std::pin::Pin<
    Box<dyn std::future::Future<Output = Result<TurnInterruptResponse, String>> + Send>,
>;

#[derive(Debug)]
struct ExecForcedShutdown(String);

impl std::fmt::Display for ExecForcedShutdown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ExecForcedShutdown {}

#[derive(Default)]
struct ExecInterrupts {
    requested: bool,
    channel_closed: bool,
    interrupt_dispatched: bool,
    pending: Option<PendingInterrupt>,
    deadline: Option<tokio::time::Instant>,
    forced: Option<String>,
}

impl ExecInterrupts {
    /// All post-listener waits share the same deadline. If the first signal
    /// arrives during turn/start, arm the deadline immediately; dispatch
    /// turn/interrupt once the newly reserved ID is known.
    async fn wait_for<T>(
        &mut self,
        operation: impl std::future::Future<Output = T>,
        interrupt_rx: &mut mpsc::Receiver<()>,
        mut request_interrupt: impl FnMut() -> Option<PendingInterrupt>,
    ) -> Result<T, String> {
        if let Some(reason) = &self.forced {
            return Err(reason.clone());
        }
        tokio::pin!(operation);
        let reason = loop {
            if self.requested && !self.interrupt_dispatched
                && let Some(request) = request_interrupt()
            {
                self.interrupt_dispatched = true;
                self.pending = Some(request);
            }
            tokio::select! {
                biased;
                _ = async {
                    match self.deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                } => break "interruption deadline expired; turn or shutdown settlement remains unconfirmed",
                signal = interrupt_rx.recv(), if !self.channel_closed => {
                    if signal.is_none() {
                        self.channel_closed = true;
                    } else if self.requested {
                        break "second interrupt requested forced shutdown; turn or shutdown settlement remains unconfirmed";
                    } else {
                        self.requested = true;
                        self.deadline = Some(tokio::time::Instant::now() + std::time::Duration::from_secs(10));
                    }
                }
                result = async {
                    match self.pending.as_mut() {
                        Some(interrupt) => interrupt.await,
                        None => std::future::pending().await,
                    }
                }, if self.pending.is_some() => {
                    self.pending = None;
                    if let Err(error) = result { warn!("turn/interrupt failed: {error}"); }
                }
                result = &mut operation => return Ok(result),
            }
        };
        self.forced = Some(reason.to_owned());
        Err(reason.to_owned())
    }
}

/// Returns whether the turn failed after its failure was reported, so the caller
/// can exit nonzero once session state and telemetry are released.
async fn run_exec_session(args: ExecRunArgs) -> anyhow::Result<bool> {
    let ExecRunArgs {
        arg0_paths,
        cli_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        command,
        config,
        dangerously_bypass_approvals_and_sandbox,
        exec_span,
        initial_operation,
        prompt_summary,
        json_mode,
        json_progress,
        last_message_file,
        model_provider,
        oss,
        skip_git_repo_check,
        stderr_with_ansi,
    } = args;

    let event_processor: Box<dyn EventProcessor> = match json_mode {
        true => Box::new(EventProcessorWithJsonOutput::new(last_message_file.clone())),
        _ => Box::new(EventProcessorWithHumanOutput::create_with_ansi(
            stderr_with_ansi,
            &config,
            last_message_file.clone(),
        )),
    };
    if oss {
        // We're in the oss section, so provider_id should be Some
        // Let's handle None case gracefully though just in case
        let provider_id = match model_provider.as_ref() {
            Some(id) => id,
            None => {
                error!("OSS provider unexpectedly not set when oss flag is used");
                return Err(anyhow::anyhow!(
                    "OSS provider not set but oss flag was used"
                ));
            }
        };
        ensure_oss_provider_ready(provider_id, &config).await?;
    }

    let default_cwd = config.cwd.to_path_buf();
    let default_approval_policy = config.permissions.approval_policy.value();
    let default_effort = config.model_reasoning_effort.clone();

    // When --yolo (dangerously_bypass_approvals_and_sandbox) is set, also skip the git repo check
    // since the user is explicitly running in an externally sandboxed environment.
    if !skip_git_repo_check
        && !dangerously_bypass_approvals_and_sandbox
        && get_git_repo_root(&default_cwd).is_none()
    {
        eprintln!("Not inside a trusted directory and --skip-git-repo-check was not specified.");
        std::process::exit(1);
    }

    // Bind before starting the agent so sandboxed tool activity cannot redirect
    // the final unsandboxed write through a link, junction or rename.
    let last_message_output = last_message_file
        .as_deref()
        .map(|path| {
            codex_file_system::BoundOutput::open(path).map_err(|error| {
                anyhow::anyhow!(
                    "failed to open last message file {}: {error}",
                    path.display()
                )
            })
        })
        .transpose()?;

    let local_runtime_paths =
        ExecServerRuntimePaths::from_optional_path(arg0_paths.codex_self_exe.clone())?;
    let state_db = codex_core::init_state_db(&config).await;
    let environment_manager = if loader_overrides.ignore_user_config {
        EnvironmentManager::from_env_with_http_client_factory(Some(local_runtime_paths), config.http_client_factory()).await?
    } else {
        EnvironmentManager::from_codex_home_with_http_client_factory(config.codex_home.clone(), Some(local_runtime_paths), config.http_client_factory())
            .await?
    };
    // Unlike shared in-process handles, this command owns one runtime home.
    // An ephemeral invocation does not introduce a durable diagnostic store.
    let record_diagnostics = !config.ephemeral;
    if record_diagnostics {
        codex_protocol::timing::observations::configure_process(config.codex_home.as_path());
    }
    let in_process_start_args = InProcessClientStartArgs {
        arg0_paths,
        config: std::sync::Arc::new(config.clone()),
        cli_overrides,
        loader_overrides,
        strict_config,
        cloud_config_bundle,
        feedback: CodexFeedback::new(),
        log_db: None,
        state_db: state_db.clone(),
        environment_manager: std::sync::Arc::new(environment_manager),
        config_warnings: Vec::new(),
        session_source: SessionSource::Exec,
        enable_codex_api_key_env: true,
        client_name: "codex_exec".to_string(),
        client_version: env!("CARGO_PKG_VERSION").to_string(),
        experimental_api: true,
        mcp_server_openai_form_elicitation: false,
        opt_out_notification_methods: json_stream_opt_out_methods(json_mode, json_progress),
        // Only the JSON stream publishes settled file bodies to its consumer.
        file_change_effects: json_mode,
        channel_capacity: DEFAULT_IN_PROCESS_CHANNEL_CAPACITY,
    };

    let mut request_ids = RequestIdSequencer::new();
    let mut client = InProcessAppServerClient::start(in_process_start_args)
        .await
        .map_err(|err| {
            anyhow::anyhow!("failed to initialize in-process app-server client: {err}")
        })?;
    for warning in client
        .initialize_response()
        .runtime_warnings()
        .iter()
        .filter(|warning| !DESKTOP_RUNTIME_WARNING_CODES.contains(&warning.code.as_str()))
    {
        eprintln!(
            "{}",
            codex_app_server_client::format_runtime_warning(warning)
        );
    }

    // Handle resume subcommand through existing `thread/list` + `thread/resume`
    // APIs so exec no longer reaches into rollout storage directly.
    let mut bootstrap_events = std::collections::VecDeque::new();
    let (primary_thread_id, thread_ephemeral, fallback_session_configured) =
        if let Some(ExecCommand::Resume(args)) = command.as_ref() {
            let thread_id =
                resolve_resume_thread_id(&client, &config, state_db.as_ref(), args).await?;
            let response: ThreadResumeResponse = send_bootstrap_request_with_response(
                &mut client,
                &mut bootstrap_events,
                ClientRequest::ThreadResume {
                    request_id: request_ids.next(),
                    params: thread_resume_params_from_config(&config, thread_id),
                },
                "thread/resume",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let session_configured =
                session_configured_from_thread_resume_response(&response, &config)
                    .map_err(anyhow::Error::msg)?;
            (
                session_configured.thread_id,
                response.thread.ephemeral,
                session_configured,
            )
        } else {
            let response: ThreadStartResponse = send_bootstrap_request_with_response(
                &mut client,
                &mut bootstrap_events,
                ClientRequest::ThreadStart {
                    request_id: request_ids.next(),
                    params: thread_start_params_from_config(&config),
                },
                "thread/start",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            let session_configured =
                session_configured_from_thread_start_response(&response, &config)
                    .map_err(anyhow::Error::msg)?;
            (
                session_configured.thread_id,
                response.thread.ephemeral,
                session_configured,
            )
        };

    let primary_thread_id_for_span = primary_thread_id.to_string();
    // Use the start/resume response as the authoritative bootstrap payload.
    // Waiting for a later streamed `SessionConfigured` event adds up to 10s of
    // avoidable startup latency on the in-process path.
    let session_configured = fallback_session_configured;

    exec_span.record("thread.id", primary_thread_id_for_span.as_str());

    // Only the first and second pending signals change shutdown behavior.
    let (interrupt_tx, mut interrupt_rx) = mpsc::channel::<()>(2);
    tokio::spawn(
        async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                tracing::debug!("Keyboard interrupt");
                match interrupt_tx.try_send(()) {
                    Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                    Err(mpsc::error::TrySendError::Closed(())) => break,
                }
            }
        }
        .in_current_span(),
    );

    let output = ExecOutput::start(event_processor);
    let mut interrupts = ExecInterrupts::default();
    macro_rules! wait_for {
        ($operation:expr, $interrupt:expr) => {
            interrupts.wait_for($operation, &mut interrupt_rx, $interrupt).await
        };
    }

    let InitialOperation {
        items,
        mut output_schema,
        allow_no_prose,
    } = initial_operation;
    if config.model_provider_id == OPENAI_PROVIDER_ID
        && let Some(schema) = &mut output_schema
    {
        strict_output_schema::lower_disjoint_output_records(schema);
    }
    let turn_cwd = session_configured.cwd.to_path_buf();
    info!("Codex initialized with event: {session_configured:?}");
    let mut output_errors = Vec::new();
    let start_ready = wait_for!(
        output.run(move |processor| {
            processor.print_config_summary(&config, &prompt_summary, &session_configured);
            processor.record_turn_submission();
        }),
        || None
    ).and_then(std::convert::identity);
    let task_id = match start_ready {
        Ok(((), error)) => {
            let output_failed = error.is_some();
            output_errors.extend(error);
            if output_failed && json_mode {
                Err("failed to deliver the exec stream header".to_owned())
            } else if interrupts.requested {
                Err("interrupted before submitting the turn".to_owned())
            } else {
                wait_for!(
                    send_request_with_response::<TurnStartResponse>(
                        &client,
                        ClientRequest::TurnStart {
                            request_id: request_ids.next(),
                            params: TurnStartParams {
                                thread_id: primary_thread_id_for_span.clone(),
                                client_user_message_id: None,
                                input: items.into_iter().map(Into::into).collect(),
                                responsesapi_client_metadata: None,
                                additional_context: None,
                                environments: None,
                                // Preserve the launch cwd after contention isolation.
                                cwd: Some(turn_cwd),
                                runtime_workspace_roots: None,
                                approval_policy: Some(default_approval_policy.into()),
                                sandbox_policy: None,
                                permission_profile: None,
                                permissions: None,
                                model: None,
                                service_tier: None,
                                effort: default_effort,
                                summary: None,
                                personality: None,
                                output_schema,
                                allow_no_prose: allow_no_prose.then_some(true),
                                collaboration_mode: None,
                            },
                        },
                        "turn/start",
                    ),
                    || None
                )
                .and_then(std::convert::identity)
                .map(|response| response.turn.id)
            }
        }
        Err(message) => Err(message),
    };

    // Track whether a fatal turn error was reported for automation-friendly
    // exit status. A human stderr delivery error does not revoke an
    // independent accepted stdout or last-message destination.
    let mut error_seen = false;
    let mut terminal_notification_seen = false;
    let mut recovery_state = recovery::ExecRecoveryState::default();
    let mut stream_error = None;
    let mut unsubscribe = false;
    match task_id {
        Ok(task_id) => {
            info!("Sent prompt with event ID: {task_id}");
            exec_span.record("turn.id", task_id.as_str());
            let mut streamed_final_message_seen = false;
            let interrupt_handle = client.request_handle();
            let interrupt_id = request_ids.next();
            let request_interrupt = || {
                let handle = interrupt_handle.clone();
                let request = ClientRequest::TurnInterrupt {
                    request_id: interrupt_id.clone(),
                    params: TurnInterruptParams {
                        thread_id: primary_thread_id_for_span.clone(),
                        turn_id: task_id.clone(),
                    },
                };
                Some(Box::pin(async move {
                    handle
                        .request_typed::<TurnInterruptResponse>(request)
                        .await
                        .map_err(|error| error.to_string())
                }) as PendingInterrupt)
            };
            loop {
                let server_event = match wait_for!(
                    async {
                        match bootstrap_events.pop_front() {
                            Some(event) => Some(event),
                            None => client.next_event().await,
                        }
                    },
                    &request_interrupt
                ) {
                    Ok(Some(event)) => event,
                    Ok(None) => break,
                    Err(message) => {
                        stream_error = Some(message);
                        break;
                    }
                };
                let render_result = match server_event {
                    InProcessServerEvent::ServerRequest(request) => {
                        if let Err(message) = wait_for!(
                            handle_server_request(&client, request, &mut error_seen),
                            &request_interrupt
                        ) {
                            stream_error = Some(message);
                            break;
                        }
                        continue;
                    }
                    InProcessServerEvent::ServerNotification(mut notification) => {
                        if !should_process_notification(
                            &notification,
                            &primary_thread_id_for_span,
                            &task_id,
                        ) {
                            continue;
                        }
                        let received_at = u64::try_from(codex_protocol::timing::process_monotonic_ns()).ok();
                        recovery_state.backfill_complete_stream(&mut notification);
                        if should_backfill_turn_completed_items(thread_ephemeral, &notification) {
                            let read_handle = client.request_handle();
                            let preparation = prepare_server_notification(
                                thread_ephemeral,
                                &primary_thread_id_for_span,
                                &task_id,
                                streamed_final_message_seen,
                                &mut notification,
                                async |completion| {
                                    recover_completed_turn_items(&read_handle, &mut request_ids, completion).await
                                },
                            );
                            match wait_for!(preparation, &request_interrupt).and_then(std::convert::identity) {
                                Ok(false) => continue,
                                Ok(true) => {}
                                Err(message) => {
                                    stream_error = Some(message);
                                    break;
                                }
                            }
                        }
                        recovery_state.observe(&notification);
                        let terminal = match &notification {
                            ServerNotification::Error(payload) if !payload.will_retry => {
                                error_seen = true;
                                None
                            }
                            ServerNotification::TurnCompleted(payload) =>
                                Some(payload.turn.status.clone()).filter(|status| *status != TurnStatus::InProgress),
                            _ => None,
                        };
                        error_seen |= matches!(&terminal, Some(TurnStatus::Failed | TurnStatus::Interrupted));
                        // Once terminal is known, the local deadline/second signal
                        // still bounds delivery, but no new turn/interrupt is needed.
                        let request_if_active = || {
                            if terminal.is_none() { request_interrupt() } else { None }
                        };
                        let rendered = wait_for!(
                            output.run(move |processor| {
                                processor.record_server_notification_received(received_at);
                                let status = processor.process_server_notification(notification);
                                (status, processor.has_streamed_final_message())
                            }),
                            request_if_active
                        ).and_then(std::convert::identity);
                        terminal_notification_seen |= terminal.is_some() && rendered.is_ok();
                        rendered
                    }
                    InProcessServerEvent::Lagged { skipped } => {
                        recovery_state.mark_gap();
                        let message = lagged_event_warning_message(skipped);
                        warn!("{message}");
                        wait_for!(
                            output.run(move |processor| {
                                let status = processor.process_warning(message);
                                (status, processor.has_streamed_final_message())
                            }),
                            &request_interrupt
                        ).and_then(std::convert::identity)
                    }
                };
                match render_result {
                    Ok(((status, has_final), error)) => {
                        streamed_final_message_seen = has_final;
                        let output_failed = error.is_some();
                        output_errors.extend(error);
                        unsubscribe = status == CodexStatus::InitiateShutdown;
                        if unsubscribe || (json_mode && output_failed) {
                            break;
                        }
                    }
                    Err(message) => {
                        stream_error = Some(message);
                        break;
                    }
                }
            }
        }
        Err(message) => stream_error = Some(message),
    }

    if !terminal_notification_seen && stream_error.is_none() {
        stream_error = Some(
            "in-process app-server event stream closed before the turn reached a terminal state"
                .to_owned(),
        );
    }
    if let Some(message) = stream_error.clone() {
        if let Ok(((), error)) = wait_for!(
            output.run(move |processor| processor.process_event_stream_error(message)),
            || None
        ).and_then(std::convert::identity) {
            output_errors.extend(error);
        }
    }

    // Canonical stdout does not depend on unsubscribe or persistence cleanup.
    // Keep the bound artifact behind client shutdown so surviving tool work
    // does not get an earlier opportunity to overwrite the published file.
    match wait_for!(output.run(|processor| processor.print_final_stdout()), || None)
        .and_then(std::convert::identity)
    {
        Ok((result, error)) => {
            output_errors.extend(result.err());
            output_errors.extend(error);
        }
        Err(message) => {
            stream_error.get_or_insert(message);
        }
    }
    if unsubscribe && let Err(error) = wait_for!(
        request_shutdown(&client, &mut request_ids, &primary_thread_id_for_span),
        || None
    ).and_then(std::convert::identity) {
        warn!("thread/unsubscribe failed during shutdown: {error}");
    }

    // Submit cleanup exactly once and retain its owner even if observation
    // expires. Dropping the observer never claims server or DB settlement.
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    let cleanup = tokio::spawn(async move {
        let result = client.shutdown_until_complete().await;
        let _ = shutdown_tx.send(result);
        if let Some(state_db) = state_db {
            state_db.stop_backfill_worker().await;
        }
    });
    let shutdown_error = match wait_for!(shutdown_rx, || None) {
        Ok(Ok(result)) => result.err().map(|error| error.to_string()),
        Ok(Err(error)) => Some(format!("session cleanup owner stopped early: {error}")),
        Err(_) => None,
    };
    match wait_for!(
        output.run(move |processor| processor.print_final_output(last_message_output)),
        || None
    ).and_then(std::convert::identity) {
        Ok((result, error)) => {
            output_errors.extend(result.err());
            output_errors.extend(error);
        }
        Err(message) => {
            stream_error.get_or_insert(message);
        }
    }
    let (shutdown_error, cleanup_finished) = match wait_for!(cleanup, || None) {
        Ok(Ok(())) => (shutdown_error, true),
        Ok(Err(error)) => (shutdown_error.or_else(|| Some(format!("session cleanup failed: {error}"))), false),
        Err(_) => (shutdown_error, false),
    };
    if let Some(error) = shutdown_error.clone() {
        error_seen = true;
        match wait_for!(
            output.run(move |processor| processor.process_invocation_error(error)),
            || None
        ).and_then(std::convert::identity) {
            Ok(((), error)) => output_errors.extend(error),
            Err(message) => {
                stream_error.get_or_insert(message);
            }
        }
    }
    if let Some(reason) = interrupts.forced {
        return Err(ExecForcedShutdown(reason).into());
    }
    if record_diagnostics && cleanup_finished && shutdown_error.is_none()
        && !tokio::task::spawn_blocking(|| {
            codex_protocol::timing::observations::drain_after_normal_shutdown(
                std::time::Duration::from_secs(2),
            )
        }).await.unwrap_or(false)
    {
        warn!("runtime observation journal drain was not confirmed");
    }
    if !output_errors.is_empty() {
        let mut errors = output_errors.into_iter().map(|error| error.to_string()).collect::<Vec<_>>();
        errors.extend(shutdown_error);
        errors.extend(stream_error);
        anyhow::bail!("failed to deliver exec output: {}", errors.join("; "));
    }
    if let Some(message) = stream_error {
        anyhow::bail!(message);
    }
    Ok(error_seen)
}

fn thread_start_params_from_config(config: &Config) -> ThreadStartParams {
    build_thread_start_params(
        config,
        thread_lifecycle_overrides_from_config(config, /*exclude_turns*/ false),
        /*session_start_source*/ None,
    )
}

fn thread_resume_params_from_config(config: &Config, thread_id: String) -> ThreadResumeParams {
    build_thread_resume_params(
        config,
        thread_id,
        thread_lifecycle_overrides_from_config(config, /*exclude_turns*/ true),
    )
}

fn thread_lifecycle_overrides_from_config(
    config: &Config,
    exclude_turns: bool,
) -> ThreadLifecycleOverrides {
    ThreadLifecycleOverrides {
        model_provider: Some(config.model_provider_id.clone()),
        cwd: Some(config.cwd.to_string_lossy().to_string()),
        permissions: permissions_selection_from_config(config),
        developer_instructions: None,
        exclude_turns,
    }
}

fn permissions_selection_from_config(config: &Config) -> Option<String> {
    config
        .permissions
        .active_permission_profile()
        .map(permission_profile_id_from_active_profile)
}

fn permission_profile_id_from_active_profile(active: ActivePermissionProfile) -> String {
    active.id
}

/// Start/resume can require client input before returning. Service requests with
/// exec's existing noninteractive policy; retain all notifications for the normal loop.
async fn send_bootstrap_request_with_response<T: serde::de::DeserializeOwned>(
    client: &mut InProcessAppServerClient,
    events: &mut std::collections::VecDeque<InProcessServerEvent>,
    request: ClientRequest,
    method: &str,
) -> Result<T, String> {
    let handle = client.request_handle();
    let pending = handle.request_typed::<T>(request);
    tokio::pin!(pending);
    loop {
        tokio::select! {
            result = &mut pending => return result.map_err(|error| format!("{method}: {error}")),
            event = client.next_event() => match event {
                Some(InProcessServerEvent::ServerRequest(request)) => {
                    let mut error_seen = false;
                    handle_server_request(client, request, &mut error_seen).await;
                    if error_seen { return Err(format!("{method}: startup client request failed")); }
                }
                Some(event) => events.push_back(event),
                None => return Err(format!("{method}: app-server event stream closed during initialization")),
            },
        }
    }
}

async fn send_request_with_response<T>(
    client: &InProcessAppServerClient,
    request: ClientRequest,
    method: &str,
) -> Result<T, String>
where
    T: serde::de::DeserializeOwned,
{
    client.request_typed(request).await.map_err(|err| {
        if method.is_empty() {
            err.to_string()
        } else {
            format!("{method}: {err}")
        }
    })
}

fn session_configured_from_thread_start_response(
    response: &ThreadStartResponse,
    config: &Config,
) -> Result<SessionConfiguredEvent, String> {
    session_configured_from_thread_response(
        &response.thread.session_id,
        &response.thread.id,
        response.thread.parent_thread_id.as_deref(),
        response.thread.thread_source.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy.to_core(),
        config.permissions.effective_permission_profile(),
        response.active_permission_profile.clone().map(Into::into),
        response.cwd.clone(),
        response.reasoning_effort.clone(),
    )
}

fn session_configured_from_thread_resume_response(
    response: &ThreadResumeResponse,
    config: &Config,
) -> Result<SessionConfiguredEvent, String> {
    session_configured_from_thread_response(
        &response.thread.session_id,
        &response.thread.id,
        response.thread.parent_thread_id.as_deref(),
        response.thread.thread_source.clone(),
        response.thread.name.clone(),
        response.thread.path.clone(),
        response.model.clone(),
        response.model_provider.clone(),
        response.service_tier.clone(),
        response.approval_policy.to_core(),
        config.permissions.effective_permission_profile(),
        response.active_permission_profile.clone().map(Into::into),
        response.cwd.clone(),
        response.reasoning_effort.clone(),
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "session mapping keeps explicit fields"
)]
fn session_configured_from_thread_response(
    session_id: &str,
    thread_id: &str,
    parent_thread_id: Option<&str>,
    thread_source: Option<codex_protocol::protocol::ThreadSource>,
    thread_name: Option<String>,
    rollout_path: Option<PathBuf>,
    model: String,
    model_provider_id: String,
    service_tier: Option<String>,
    approval_policy: AskForApproval,
    permission_profile: PermissionProfile,
    active_permission_profile: Option<codex_protocol::models::ActivePermissionProfile>,
    cwd: AbsolutePathBuf,
    reasoning_effort: Option<codex_protocol::openai_models::ReasoningEffort>,
) -> Result<SessionConfiguredEvent, String> {
    let session_id = SessionId::from_string(session_id)
        .map_err(|err| format!("session id `{session_id}` is invalid: {err}"))?;
    let thread_id = ThreadId::from_string(thread_id)
        .map_err(|err| format!("thread id `{thread_id}` is invalid: {err}"))?;
    let parent_thread_id = parent_thread_id
        .map(ThreadId::from_string)
        .transpose()
        .map_err(|err| format!("parent thread id is invalid: {err}"))?;

    Ok(SessionConfiguredEvent {
        session_id,
        thread_id,
        forked_from_id: None,
        parent_thread_id,
        thread_source,
        thread_name,
        model,
        model_provider_id,
        service_tier,
        approval_policy,
        permission_profile,
        active_permission_profile,
        cwd,
        reasoning_effort,
        initial_messages: None,
        rollout_path,
    })
}

fn lagged_event_warning_message(skipped: usize) -> String {
    format!("in-process app-server event stream lagged; dropped {skipped} events")
}

fn should_process_notification(
    notification: &ServerNotification,
    thread_id: &str,
    turn_id: &str,
) -> bool {
    match notification {
        ServerNotification::ConfigWarning(_) | ServerNotification::DeprecationNotice(_) => true,
        // TODO(anp) resolve duplicate startup warnings
        ServerNotification::Warning(notification) => notification
            .thread_id
            .as_deref()
            .is_none_or(|candidate| candidate == thread_id),
        ServerNotification::Error(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::HookCompleted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::HookStarted(notification) => {
            notification.thread_id == thread_id
                && notification
                    .turn_id
                    .as_deref()
                    .is_none_or(|candidate| candidate == turn_id)
        }
        ServerNotification::ItemCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ItemStarted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::AgentMessageDelta(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::CommandExecutionOutputDelta(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::McpToolCallProgress(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelRerouted(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ModelVerification(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::ThreadTokenUsageUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnCompleted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        ServerNotification::TurnDiffUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnPlanUpdated(notification) => {
            notification.thread_id == thread_id && notification.turn_id == turn_id
        }
        ServerNotification::TurnStarted(notification) => {
            notification.thread_id == thread_id && notification.turn.id == turn_id
        }
        _ => false,
    }
}

async fn prepare_server_notification(
    thread_ephemeral: bool,
    thread_id: &str,
    turn_id: &str,
    streamed_final_message_seen: bool,
    notification: &mut ServerNotification,
    recover_items: impl AsyncFnOnce(&TurnCompletedNotification)
        -> Result<Vec<AppServerThreadItem>, String>,
) -> Result<bool, String> {
    // Filter before opening history: attached agents' completions are not ours to recover.
    if !should_process_notification(notification, thread_id, turn_id) {
        return Ok(false);
    }
    if !should_backfill_turn_completed_items(thread_ephemeral, notification) {
        return Ok(true);
    }
    let ServerNotification::TurnCompleted(payload) = notification else {
        return Ok(true);
    };
    // Terminal notifications can survive queue pressure that drops item completions.
    match recover_items(payload).await {
        Ok(items) => payload.turn.items = items,
        Err(error) => {
            let message = format!("failed to recover completed turn output: {error}");
            if payload.turn.status == codex_app_server_protocol::TurnStatus::Completed
                && event_processor::authoritative_final_message(payload).is_none()
                && !streamed_final_message_seen
            {
                return Err(message);
            }
            // Missing tool reconciliation must not invalidate an authoritative final result.
            warn!("{message}");
        }
    }
    Ok(true)
}

async fn recover_completed_turn_items(
    handle: &InProcessAppServerRequestHandle,
    request_ids: &mut RequestIdSequencer,
    completion: &TurnCompletedNotification,
) -> Result<Vec<AppServerThreadItem>, String> {
    const MAX_TURN_PAGES: usize = 4;
    let terminal = &completion.turn;
    let timing = completion.timing.as_ref().or(terminal.timing.as_ref());
    let surfaced_result = completion
        .surfaced_result
        .as_ref()
        .or(terminal.surfaced_result.as_ref());

    // thread/items/list has a turn ID filter, but item pages alone cannot
    // prove terminal settlement or distinguish same-ID attempts. Use bounded
    // full turn pages from the real history API and validate its turn receipt.
    // The in-process turn/start reserves a fresh v7 ID (no caller-supplied
    // turn ID or replay key). Older IDs retain the compatibility path.
    if matches!(
        terminal.status,
        TurnStatus::Completed | TurnStatus::Failed | TurnStatus::Interrupted
    ) && terminal.completed_at.is_some()
        && Uuid::parse_str(&terminal.id).is_ok_and(|id| id.get_version_num() == 7)
    {
        let mut cursor = None;
        for _ in 0..MAX_TURN_PAGES {
            let Ok(page) = handle
                .request_typed::<ThreadTurnsListResponse>(ClientRequest::ThreadTurnsList {
                    request_id: request_ids.next(),
                    params: ThreadTurnsListParams {
                        thread_id: completion.thread_id.clone(),
                        cursor: cursor.clone(),
                        limit: Some(1),
                        sort_direction: Some(SortDirection::Desc),
                        items_view: Some(TurnItemsView::Full),
                    },
                })
                .await
            else {
                break;
            };
            if page.data.len() > 1 {
                break;
            }
            if let Some(turn) = page.data.into_iter().find(|turn| turn.id == terminal.id) {
                if turn.items_view == TurnItemsView::Full
                    && !turn.items.is_empty()
                    && turn.status == terminal.status
                    && turn.error == terminal.error
                    && turn.started_at == terminal.started_at
                    && turn.completed_at == terminal.completed_at
                    && turn.duration_ms == terminal.duration_ms
                    && turn.timing.as_ref() == timing
                    && turn.surfaced_result.as_ref() == surfaced_result
                    && timing
                        .and_then(|timing| timing.final_answer.as_ref())
                        .and_then(|answer| answer.message.as_ref())
                        .is_none_or(|message| turn.items.iter().any(|item| {
                            item.id() == message.item_id
                                && final_message_candidate(item)
                                    .is_some_and(|(text, _)| text == message.text)
                        }))
                {
                    return Ok(turn.items);
                }
                // An older page cannot make a mismatched target authoritative.
                break;
            }
            if page.next_cursor.is_none() || page.next_cursor == cursor {
                break;
            }
            cursor = page.next_cursor;
        }
    }

    // Keep the legacy compatibility read when the bounded API is unavailable,
    // lacks matching terminal metadata, or did not reach the target in budget.
    let response = handle
        .request_typed::<ThreadReadResponse>(ClientRequest::ThreadRead {
            request_id: request_ids.next(),
            params: ThreadReadParams {
                thread_id: completion.thread_id.clone(),
                include_turns: true,
            },
        })
        .await
        .map_err(|error| format!("thread/read: {error}"))?;
    turn_items_for_thread(response.thread, &terminal.id)
        .ok_or_else(|| format!("thread/read did not contain completed turn {}", terminal.id))
}

/// Returns true only when `exec` can safely recover missing turn items from
/// rollout-backed thread history.
fn should_backfill_turn_completed_items(
    thread_ephemeral: bool,
    notification: &ServerNotification,
) -> bool {
    let ServerNotification::TurnCompleted(payload) = notification else {
        return false;
    };

    !thread_ephemeral && payload.turn.items.is_empty()
}

fn turn_items_for_thread(
    thread: AppServerThread,
    turn_id: &str,
) -> Option<Vec<AppServerThreadItem>> {
    thread
        .turns
        .into_iter()
        .find(|turn| turn.id == turn_id)
        .map(|turn| turn.items)
}

fn all_thread_source_kinds() -> Vec<ThreadSourceKind> {
    vec![
        ThreadSourceKind::Cli,
        ThreadSourceKind::VsCode,
        ThreadSourceKind::Exec,
        ThreadSourceKind::AppServer,
        ThreadSourceKind::SubAgent,
        ThreadSourceKind::SubAgentReview,
        ThreadSourceKind::SubAgentCompact,
        ThreadSourceKind::SubAgentThreadSpawn,
        ThreadSourceKind::SubAgentOther,
        ThreadSourceKind::Unknown,
    ]
}

fn latest_thread_cwd(thread: &AppServerThread) -> &Path {
    // The shared summary reduces both TurnContext and accepted settings updates.
    thread.cwd.as_path()
}

async fn resume_candidate_accepts_direct_input(thread: &AppServerThread) -> anyhow::Result<bool> {
    if !matches!(
        &thread.source,
        codex_app_server_protocol::SessionSource::SubAgent(
            codex_protocol::protocol::SubAgentSource::ThreadSpawn { .. }
        )
    ) {
        return Ok(true);
    }
    // Only spawned candidates need hydration. Use the canonical reader and
    // effective-version reducer, including compressed and legacy histories.
    let path = thread.path.as_deref().ok_or_else(|| {
        anyhow::anyhow!(
            "cannot determine continuation eligibility for thread {}",
            thread.id
        )
    })?;
    let history = codex_core::RolloutRecorder::get_rollout_history(path).await?;
    let codex_protocol::protocol::InitialHistory::Resumed(resumed) = &history else {
        anyhow::bail!("missing thread history");
    };
    anyhow::ensure!(
        Uuid::parse_str(&thread.id)? == Uuid::parse_str(&resumed.conversation_id.to_string())?,
        "thread history identity mismatch for {}",
        thread.id
    );
    let Some((source, _)) = history.get_resumed_session_sources() else {
        anyhow::bail!("missing session source for thread {}", thread.id);
    };
    Ok(source.accepts_direct_user_input(history.get_multi_agent_version()))
}

fn cwds_match(current_cwd: &Path, session_cwd: &Path) -> bool {
    path_utils::paths_match_after_normalization(current_cwd, session_cwd)
}

async fn last_resumable_thread_in_page(
    threads: Vec<AppServerThread>,
    cwd: &Path,
    all: bool,
    cwd_filtered_out: &mut bool,
    ineligible_filtered_out: &mut bool,
) -> anyhow::Result<Option<String>> {
    for thread in threads {
        // Scope the candidate before fallible spawned-worker hydration.
        if !all && !cwds_match(cwd, latest_thread_cwd(&thread)) {
            *cwd_filtered_out = true;
            continue;
        }
        if !resume_candidate_accepts_direct_input(&thread).await? {
            *ineligible_filtered_out = true;
            continue;
        }
        return Ok(Some(thread.id));
    }
    Ok(None)
}

async fn resolve_resume_thread_id(
    client: &InProcessAppServerClient,
    config: &Config,
    state_db: Option<&StateDbHandle>,
    args: &crate::cli::ResumeArgs,
) -> anyhow::Result<String> {
    let model_providers = resume_lookup_model_providers(config, args);

    if args.last {
        let mut cursor = None;
        let mut cwd_filtered_out = false;
        let mut ineligible_filtered_out = false;
        loop {
            let response: ThreadListResponse = send_request_with_response(
                client,
                ClientRequest::ThreadList {
                    request_id: RequestId::Integer(0),
                    params: ThreadListParams {
                        project_id: None,
                        cursor,
                        limit: Some(100),
                        sort_key: Some(ThreadSortKey::UpdatedAt),
                        sort_direction: None,
                        model_providers: model_providers.clone(),
                        source_kinds: Some(all_thread_source_kinds()),
                        archived: Some(false),
                        parent_thread_id: None,
                        ancestor_thread_id: None,
                        cwd: None,
                        use_state_db_only: None,
                        search_term: None,
                    },
                },
                "thread/list",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            if let Some(id) = last_resumable_thread_in_page(
                response.data,
                config.cwd.as_path(),
                args.all,
                &mut cwd_filtered_out,
                &mut ineligible_filtered_out,
            )
            .await?
            {
                return Ok(id);
            }
            let Some(next_cursor) = response.next_cursor else {
                if cwd_filtered_out {
                    anyhow::bail!(
                        "resumable sessions were found for model provider `{}`, but none match the current working directory `{}`; use --all to ignore the working-directory filter",
                        config.model_provider_id,
                        config.cwd.display()
                    );
                }
                if ineligible_filtered_out {
                    anyhow::bail!(
                        "no eligible resumable session found: spawned V2 workers do not accept direct user input"
                    );
                }
                if has_resumable_thread_for_any_provider(client).await? {
                    anyhow::bail!(
                        "resumable sessions were found, but none match model provider `{}`",
                        config.model_provider_id
                    );
                }
                anyhow::bail!("no eligible resumable session found");
            };
            cursor = Some(next_cursor);
        }
    }

    let Some(session_id) = args.session_id.as_deref() else {
        anyhow::bail!("resume requires a session ID or name, or the --last flag");
    };
    if Uuid::parse_str(session_id).is_ok() {
        return Ok(session_id.to_string());
    }
    let mut cwd_filtered_out = false;
    if let Some(state_db) = state_db {
        // SQLite owns explicit titles. It stores a canonicalized cwd (a verbatim path on Windows),
        // so compare cwd after normalization like the other lookups instead of in SQL.
        let titled_threads = state_db
            .find_threads_by_exact_title(
                session_id,
                &[],
                /*model_providers*/ None,
                /*archived_only*/ false,
            )
            .await?;
        for thread in titled_threads {
            // A first-message fallback is not a name; let genuine legacy names
            // resolve through the compatibility index below.
            if thread.thread_name() != Some(session_id) {
                continue;
            }
            if args.all || cwds_match(config.cwd.as_path(), &thread.cwd) {
                return Ok(thread.id.to_string());
            }
            cwd_filtered_out = true;
        }
        if let Some((_, session_meta)) =
            find_thread_meta_by_name_str(&config.codex_home, session_id, Some(state_db.as_ref()))
                .await?
        {
            if args.all || cwds_match(config.cwd.as_path(), &session_meta.meta.cwd) {
                return Ok(session_meta.meta.id.to_string());
            }
            cwd_filtered_out = true;
        }
    }

    let mut cursor = None;
    loop {
        let response: ThreadListResponse = send_request_with_response(
            client,
            ClientRequest::ThreadList {
                request_id: RequestId::Integer(0),
                params: ThreadListParams {
                    project_id: None,
                    cursor,
                    limit: Some(100),
                    sort_key: Some(ThreadSortKey::UpdatedAt),
                    sort_direction: None,
                    model_providers: model_providers.clone(),
                    source_kinds: Some(all_thread_source_kinds()),
                    archived: Some(false),
                    parent_thread_id: None,
                    ancestor_thread_id: None,
                    cwd: None,
                    use_state_db_only: None,
                    search_term: Some(session_id.to_string()),
                },
            },
            "thread/list",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        for thread in response.data {
            if thread.name.as_deref() != Some(session_id) {
                continue;
            }
            if args.all || cwds_match(config.cwd.as_path(), latest_thread_cwd(&thread)) {
                return Ok(thread.id);
            }
            cwd_filtered_out = true;
        }
        let Some(next_cursor) = response.next_cursor else {
            if cwd_filtered_out {
                anyhow::bail!(
                    "a resumable session named `{session_id}` was found, but it does not match the current working directory `{}`; use --all to ignore the working-directory filter",
                    config.cwd.display()
                );
            }
            anyhow::bail!("no resumable session named `{session_id}` found");
        };
        cursor = Some(next_cursor);
    }
}

async fn has_resumable_thread_for_any_provider(
    client: &InProcessAppServerClient,
) -> anyhow::Result<bool> {
    let mut cursor = None;
    loop {
        let response: ThreadListResponse = send_request_with_response(
            client,
            ClientRequest::ThreadList {
                request_id: RequestId::Integer(0),
                params: ThreadListParams {
                    project_id: None,
                    cursor,
                    limit: Some(100),
                    sort_key: Some(ThreadSortKey::UpdatedAt),
                    sort_direction: None,
                    model_providers: Some(Vec::new()),
                    source_kinds: Some(all_thread_source_kinds()),
                    archived: Some(false),
                    parent_thread_id: None,
                    ancestor_thread_id: None,
                    cwd: None,
                    use_state_db_only: None,
                    search_term: None,
                },
            },
            "thread/list",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        for thread in response.data {
            if resume_candidate_accepts_direct_input(&thread).await? {
                return Ok(true);
            }
        }
        let Some(next_cursor) = response.next_cursor else {
            return Ok(false);
        };
        cursor = Some(next_cursor);
    }
}

fn resume_lookup_model_providers(
    config: &Config,
    args: &crate::cli::ResumeArgs,
) -> Option<Vec<String>> {
    if args.last {
        Some(vec![config.model_provider_id.clone()])
    } else {
        Some(Vec::new())
    }
}

fn canceled_mcp_server_elicitation_response() -> Result<Value, String> {
    serde_json::to_value(McpServerElicitationRequestResponse {
        action: McpServerElicitationAction::Cancel,
        content: None,
        meta: None,
    })
    .map_err(|err| format!("failed to encode mcp elicitation response: {err}"))
}

async fn request_shutdown(
    client: &InProcessAppServerClient,
    request_ids: &mut RequestIdSequencer,
    thread_id: &str,
) -> Result<(), String> {
    let request = ClientRequest::ThreadUnsubscribe {
        request_id: request_ids.next(),
        params: ThreadUnsubscribeParams {
            thread_id: thread_id.to_string(),
        },
    };
    send_request_with_response::<ThreadUnsubscribeResponse>(client, request, "thread/unsubscribe")
        .await
        .map(|_| ())
}

async fn resolve_server_request(
    client: &InProcessAppServerClient,
    request_id: RequestId,
    value: serde_json::Value,
    method: &str,
) -> Result<(), String> {
    client
        .resolve_server_request(request_id, value)
        .await
        .map_err(|err| format!("failed to resolve `{method}` server request: {err}"))
}

async fn reject_server_request(
    client: &InProcessAppServerClient,
    request_id: RequestId,
    method: &str,
    reason: String,
) -> Result<(), String> {
    client
        .reject_server_request(
            request_id,
            JSONRPCErrorError {
                code: -32000,
                message: reason,
                data: None,
            },
        )
        .await
        .map_err(|err| format!("failed to reject `{method}` server request: {err}"))
}

async fn handle_server_request(
    client: &InProcessAppServerClient,
    request: ServerRequest,
    error_seen: &mut bool,
) {
    let handle_result = match request {
        ServerRequest::McpServerElicitationRequest { request_id, .. } => {
            // Exec auto-cancels elicitation instead of surfacing it
            // interactively. Preserve that behavior for attached subagent
            // threads too so we do not turn a cancel into a decline/error.
            match canceled_mcp_server_elicitation_response() {
                Ok(value) => {
                    resolve_server_request(
                        client,
                        request_id,
                        value,
                        "mcpServer/elicitation/request",
                    )
                    .await
                }
                Err(err) => Err(err),
            }
        }
        ServerRequest::CommandExecutionRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/commandExecution/requestApproval",
                format!(
                    "command execution approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::FileChangeRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/fileChange/requestApproval",
                format!(
                    "file change approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::ToolRequestUserInput { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/tool/requestUserInput",
                format!(
                    "request_user_input is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::DynamicToolCall { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/tool/call",
                format!(
                    "dynamic tool calls are not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
        ServerRequest::ChatgptAuthTokensRefresh { request_id, .. } => {
            reject_server_request(
                client,
                request_id,
                "account/chatgptAuthTokens/refresh",
                "chatgpt auth token refresh is not supported in exec mode".to_string(),
            )
            .await
        }
        ServerRequest::AttestationGenerate { request_id, .. } => {
            reject_server_request(
                client,
                request_id,
                "attestation/generate",
                "attestation generation is not supported in exec mode".to_string(),
            )
            .await
        }
        ServerRequest::ApplyPatchApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "applyPatchApproval",
                format!(
                    "apply_patch approval is not supported in exec mode for thread `{}`",
                    params.conversation_id
                ),
            )
            .await
        }
        ServerRequest::ExecCommandApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "execCommandApproval",
                format!(
                    "exec command approval is not supported in exec mode for thread `{}`",
                    params.conversation_id
                ),
            )
            .await
        }
        ServerRequest::PermissionsRequestApproval { request_id, params } => {
            reject_server_request(
                client,
                request_id,
                "item/permissions/requestApproval",
                format!(
                    "permissions approval is not supported in exec mode for thread `{}`",
                    params.thread_id
                ),
            )
            .await
        }
    };

    if let Err(err) = handle_result {
        *error_seen = true;
        warn!("{err}");
    }
}

async fn load_output_schema(path: Option<PathBuf>) -> anyhow::Result<Option<Value>> {
    use anyhow::Context;
    use tokio::io::AsyncReadExt;
    let Some(path) = path else {
        return Ok(None);
    };
    let file = tokio::fs::File::open(&path)
        .await
        .with_context(|| format!("Failed to read output schema file {}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_PROMPT_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)
        .await
        .with_context(|| format!("Failed to read output schema file {}", path.display()))?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_PROMPT_INPUT_BYTES,
        "Output schema file {} exceeds the 64 MiB limit",
        path.display()
    );
    serde_json::from_slice(&bytes)
        .with_context(|| format!("Output schema file {} is not valid JSON", path.display()))
        .map(Some)
}

async fn prepare_initial_operation(
    command: Option<&ExecCommand>,
    prompt: Option<String>,
    mut images: Vec<PathBuf>,
    output_schema_path: Option<PathBuf>,
    allow_no_prose: bool,
) -> anyhow::Result<(InitialOperation, String)> {
    let verification = matches!(command, Some(ExecCommand::Verify { .. }));
    let output_schema = if verification && output_schema_path.is_none() {
        Some(serde_json::from_str(include_str!(
            "../output-contracts/verification.json"
        ))?)
    } else {
        load_output_schema(output_schema_path).await?
    };
    let prompt = match command {
        Some(ExecCommand::Verify {
            prompt: verification_prompt,
        }) => verification_prompt.clone().or(prompt),
        _ => prompt,
    };
    let prompt_text = match command {
        Some(ExecCommand::Resume(args)) => {
            images.extend(args.images.iter().cloned());
            match args.prompt.clone().or(prompt) {
                None if !images.is_empty() => {
                    read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend).unwrap_or_default()
                }
                prompt => resolve_prompt(prompt),
            }
        }
        // Without a positional prompt, piped stdin is the prompt itself (not an
        // appended `<stdin>` block); images make an absent prompt optional.
        None | Some(ExecCommand::Verify { .. }) => match prompt {
            None if !images.is_empty() => {
                read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend).unwrap_or_default()
            }
            prompt => resolve_root_prompt(prompt),
        },
        Some(ExecCommand::Review(_)) => {
            anyhow::bail!("review requests are not available through the app-server protocol")
        }
    };
    anyhow::ensure!(
        !prompt_text.trim().is_empty() || !images.is_empty(),
        "No task provided: supply a nonempty prompt, stdin, or an image"
    );
    let mut items: Vec<UserInput> = images
        .into_iter()
        .map(|path| UserInput::LocalImage { path, detail: None })
        .collect();
    if !prompt_text.is_empty() {
        items.push(UserInput::Text {
            text: prompt_text.clone(),
            text_elements: Vec::new(),
        });
    }
    Ok((
        InitialOperation {
            items,
            output_schema,
            allow_no_prose,
        },
        prompt_text,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PromptDecodeError {
    InvalidUtf8 { valid_up_to: usize },
    InvalidUtf16 { encoding: &'static str },
    UnsupportedBom { encoding: &'static str },
}

impl std::fmt::Display for PromptDecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PromptDecodeError::InvalidUtf8 { valid_up_to } => write!(
                f,
                "input is not valid UTF-8 (invalid byte at offset {valid_up_to}). Convert it to UTF-8 and retry (e.g., `iconv -f <ENC> -t UTF-8 prompt.txt`)."
            ),
            PromptDecodeError::InvalidUtf16 { encoding } => write!(
                f,
                "input looked like {encoding} but could not be decoded. Convert it to UTF-8 and retry."
            ),
            PromptDecodeError::UnsupportedBom { encoding } => write!(
                f,
                "input appears to be {encoding}. Convert it to UTF-8 and retry."
            ),
        }
    }
}

fn decode_prompt_bytes(input: &[u8]) -> Result<String, PromptDecodeError> {
    let input = input.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(input);

    if input.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) {
        return Err(PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32LE",
        });
    }

    if input.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return Err(PromptDecodeError::UnsupportedBom {
            encoding: "UTF-32BE",
        });
    }

    if let Some(rest) = input.strip_prefix(&[0xFF, 0xFE]) {
        return decode_utf16(rest, "UTF-16LE", u16::from_le_bytes);
    }

    if let Some(rest) = input.strip_prefix(&[0xFE, 0xFF]) {
        return decode_utf16(rest, "UTF-16BE", u16::from_be_bytes);
    }

    std::str::from_utf8(input)
        .map(str::to_string)
        .map_err(|e| PromptDecodeError::InvalidUtf8 {
            valid_up_to: e.valid_up_to(),
        })
}

fn decode_utf16(
    input: &[u8],
    encoding: &'static str,
    decode_unit: fn([u8; 2]) -> u16,
) -> Result<String, PromptDecodeError> {
    if !input.len().is_multiple_of(2) {
        return Err(PromptDecodeError::InvalidUtf16 { encoding });
    }

    let units: Vec<u16> = input
        .as_chunks::<2>()
        .0
        .iter()
        .map(|chunk| decode_unit(*chunk))
        .collect();

    String::from_utf16(&units).map_err(|_| PromptDecodeError::InvalidUtf16 { encoding })
}

// Allow large piped documents, including UTF-16 input, without unbounded allocation.
const MAX_PROMPT_INPUT_BYTES: u64 = 64 * 1024 * 1024;

fn read_prompt_input(reader: impl Read) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(MAX_PROMPT_INPUT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_PROMPT_INPUT_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("prompt input exceeds the {MAX_PROMPT_INPUT_BYTES}-byte limit"),
        ));
    }
    Ok(bytes)
}

fn read_prompt_from_stdin(behavior: StdinPromptBehavior) -> Option<String> {
    let stdin_is_terminal = std::io::stdin().is_terminal();

    match behavior {
        StdinPromptBehavior::RequiredIfPiped if stdin_is_terminal => {
            eprintln!(
                "No prompt provided. Either specify one as an argument or pipe the prompt into stdin."
            );
            std::process::exit(1);
        }
        StdinPromptBehavior::RequiredIfPiped => {
            eprintln!("Reading prompt from stdin...");
        }
        StdinPromptBehavior::Forced => {}
        StdinPromptBehavior::OptionalAppend if stdin_is_terminal => return None,
        StdinPromptBehavior::OptionalAppend => {
            eprintln!("Reading additional input from stdin...");
        }
    }

    let bytes = match read_prompt_input(std::io::stdin().lock()) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("Failed to read prompt from stdin: {e}");
            std::process::exit(1);
        }
    };

    let buffer = match decode_prompt_bytes(&bytes) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Failed to read prompt from stdin: {e}");
            std::process::exit(1);
        }
    };

    if buffer.trim().is_empty() {
        match behavior {
            StdinPromptBehavior::OptionalAppend => None,
            StdinPromptBehavior::RequiredIfPiped | StdinPromptBehavior::Forced => {
                eprintln!("No prompt provided via stdin.");
                std::process::exit(1);
            }
        }
    } else {
        Some(buffer)
    }
}

fn prompt_with_stdin_context(prompt: &str, stdin_text: &str) -> String {
    let mut combined = format!("{prompt}\n\n<stdin>\n{stdin_text}");
    if !stdin_text.ends_with('\n') {
        combined.push('\n');
    }
    combined.push_str("</stdin>");
    combined
}

fn resolve_prompt(prompt_arg: Option<String>) -> String {
    match prompt_arg {
        Some(p) if p != "-" => p,
        maybe_dash => {
            let behavior = if matches!(maybe_dash.as_deref(), Some("-")) {
                StdinPromptBehavior::Forced
            } else {
                StdinPromptBehavior::RequiredIfPiped
            };
            let Some(prompt) = read_prompt_from_stdin(behavior) else {
                unreachable!("required stdin prompt should produce content");
            };
            prompt
        }
    }
}

fn resolve_root_prompt(prompt_arg: Option<String>) -> String {
    match prompt_arg {
        Some(prompt) if prompt != "-" => {
            if let Some(stdin_text) = read_prompt_from_stdin(StdinPromptBehavior::OptionalAppend) {
                prompt_with_stdin_context(&prompt, &stdin_text)
            } else {
                prompt
            }
        }
        maybe_dash => resolve_prompt(maybe_dash),
    }
}
