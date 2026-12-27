//! Running exec from parsed options to an exit status.

// - In the default output mode, it is paramount that the only thing written to
//   stdout is the final message (if any).
// - In --json mode, stdout must be valid JSONL, one event per line.
// For both modes, any other output must be written to stderr.
#![recursion_limit = "256"]
#![deny(clippy::print_stdout)]

mod cli;
mod event_processor;
pub(crate) mod exec_events;
mod input;
mod launch_config;
mod output;
mod recovery;
mod resume;
mod server;
mod session;
mod strict_output_schema;
mod telemetry;
mod thread_lifecycle;

pub use cli::Cli;
pub use cli::Command;
use codex_arg0::Arg0DispatchPaths;
use codex_cloud_config::cloud_config_bundle_loader_for_storage;
use codex_config::CloudConfigBundleLoader;
use codex_config::DEFAULT_CHATGPT_BASE_URL;
use codex_config::LoaderOverrides;
use codex_config::canonicalize_chatgpt_base_url;
use codex_core::check_execpolicy_for_warnings;
use codex_core::config::Config;
use codex_core::config::ConfigBuilder;
use codex_core::config::ConfigOverrides;
use codex_core::config::find_codex_home_async;
use codex_core::config::resolve_profile_v2_config_path;
use codex_core::format_exec_policy_error_with_source;
use codex_login::AuthConfig;
use codex_login::default_client::set_default_client_residency_requirement;
use codex_login::default_client::set_default_originator;
use codex_login::enforce_login_restrictions;
use codex_otel::set_parent_from_context;
use codex_otel::traceparent_context_from_env;
use codex_protocol::protocol::AskForApproval;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_absolute_path::canonicalize_existing_preserving_symlinks;
use codex_utils_cli::SharedCliOptions;
pub use event_processor::jsonl::CodexStatus;
pub use event_processor::jsonl::EventProcessorWithJsonOutput;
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
use std::path::PathBuf;
use supports_color::Stream;
use tracing::Instrument;
use tracing::warn;
use tracing_subscriber::prelude::*;

use crate::cli::Command as ExecCommand;
use crate::input::InitialOperation;
use crate::input::prepare_initial_operation;
use crate::resume::ResumeTarget;
use crate::session::ExecForcedShutdown;
use crate::session::run_exec_session;
use launch_config::load_bootstrap_config_or_exit;
use telemetry::build_exec_otel_provider;
use telemetry::exec_root_span;
use telemetry::exec_stderr_env_filter;

const EXEC_LOG_TARGET: &str = module_path!();

enum SessionMode<'a> {
    Fresh,
    Verify,
    Resume { target: ResumeTarget<'a>, all: bool },
}

struct ExecRunArgs<'a> {
    arg0_paths: Arg0DispatchPaths,
    cli_overrides: Vec<(String, codex_config::TomlValue)>,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    cloud_config_bundle: CloudConfigBundleLoader,
    mode: SessionMode<'a>,
    config: Config,
    exec_span: tracing::Span,
    initial_operation: InitialOperation,
    prompt_summary: String,
    json_mode: bool,
    json_progress: bool,
    last_message_file: Option<PathBuf>,
    skip_git_repo_check: bool,
    stderr_with_ansi: bool,
}

pub async fn run_main(cli: Cli, arg0_paths: Arg0DispatchPaths) -> anyhow::Result<()> {
    let Cli {
        command,
        strict_config,
        shared,
        skip_git_repo_check,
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
    let mode = match command.as_ref() {
        None => SessionMode::Fresh,
        Some(ExecCommand::Verify { .. }) => SessionMode::Verify,
        Some(ExecCommand::Resume(args)) => SessionMode::Resume {
            target: ResumeTarget::from_args(args)?,
            all: args.all,
        },
    };
    if let Err(err) = set_default_originator("codex_exec".to_string()) {
        tracing::warn!(?err, "Failed to set codex exec originator override {err:?}");
    }
    let shared = shared.into_inner();
    let SharedCliOptions {
        mut images,
        model: model_cli_arg,
        config_profile_v2,
        permissions,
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
    // Parse `-c` overrides from the CLI.
    let cli_kv_overrides = match config_overrides.parse_overrides() {
        Ok(v) => v,
        #[allow(clippy::print_stderr)]
        Err(e) => {
            eprintln!("Error parsing -c overrides: {e}");
            std::process::exit(1);
        }
    };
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
    let cloud_config_bundle = cloud_config_bundle_loader_for_storage(
        codex_home.to_path_buf(),
        chatgpt_base_url,
    )
    .await;
    let mut run_cli_overrides = cli_kv_overrides.clone();
    // The embedded server reloads from the CLI layer, not the harness overrides.
    if let Some(profile) = &permissions {
        run_cli_overrides.push((
            "default_permissions".to_string(),
            codex_config::TomlValue::String(profile.clone()),
        ));
    }
    let run_loader_overrides = loader_overrides.clone();
    let run_cloud_config_bundle = cloud_config_bundle.clone();

    let overrides = ConfigOverrides {
        model: model_cli_arg,
        // Default to never ask for approvals in headless mode.
        approval_policy: None,
        headless_approval_policy: Some(AskForApproval::Never),
        default_permissions: permissions,
        cwd: resolved_cwd,
        workspace_roots: None,
        service_tier: None,
        codex_self_exe: arg0_paths.codex_self_exe.clone(),
        base_instructions: None,
        developer_instructions: None,
        personality: None,
        show_raw_agent_reasoning: None,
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
    if config.permissions.is_retrieval_fixture() {
        if !matches!(mode, SessionMode::Fresh) {
            anyhow::bail!("a retrieval fixture requires a fresh exec session");
        }
        // Give the offline study a positive admission receipt before any model call.
        #[allow(clippy::print_stderr)]
        if let Some(active) = config.permissions.active_permission_profile() {
            eprintln!("Bound immutable retrieval corpus: {}", active.id);
        } else {
            anyhow::bail!("retrieval fixture has no active permission profile");
        }
    }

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

    if let Err(err) = enforce_login_restrictions(&AuthConfig::from_config(&config)).await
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
    if let Err(error) = tracing_subscriber::registry()
        .with(fmt_layer)
        .with(otel_tracing_layer)
        .with(otel_logger_layer)
        .try_init()
        && error.subscriber_installed()
    {
        warn!(%error, "tracing is active without the log bridge");
    }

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
        mode,
        config,
        exec_span: exec_span.clone(),
        initial_operation,
        prompt_summary,
        json_mode,
        json_progress,
        last_message_file,
        skip_git_repo_check,
        stderr_with_ansi,
    })
    .instrument(exec_span)
    .await;
    if turn_result.as_ref().is_err_and(anyhow::Error::is::<ExecForcedShutdown>) {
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
