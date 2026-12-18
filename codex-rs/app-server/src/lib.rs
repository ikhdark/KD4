//! Standalone startup owns the router and processor until both have drained.
//! Embedded clients use `in_process` and share the same request handlers.

#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]

use codex_app_server_config::config_manager;
use codex_app_server_config::config_warnings::{config_warning_from_error, exec_policy_config_warning, project_config_warning};
use codex_app_server_rpc::{error_code, outgoing_message};
use codex_arg0::Arg0DispatchPaths;
use codex_config::LoaderOverrides;
use codex_config::NoopThreadConfigLoader;
use codex_core::resolve_installation_id;
use codex_login::default_client::set_default_client_residency_requirement;
use codex_utils_cli::CliConfigOverrides;
use std::io::ErrorKind;
use std::io::Result as IoResult;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::analytics::analytics_rpc_transport;
use crate::analytics::analytics_events_client_from_config;
use crate::config_manager::ConfigManager;
use crate::connection::OutboundControlEvent;
use crate::connection::spawn_outbound_router;
use codex_app_server_handlers::MessageProcessor;
use codex_app_server_handlers::MessageProcessorArgs;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::OutgoingMessageSender;
use crate::shutdown::NormalDrain;
use crate::shutdown::RuntimeTaskOwners;
use crate::shutdown::finish_runtime_task_groups;
use crate::shutdown::startup_shutdown_signal;
use crate::standalone::ProcessorTask;
use crate::startup::SQLITE_RECOVERY_CONFIG_WARNING_SUMMARY;
use crate::startup::emit_startup_warning;
use crate::startup::finish_startup_config_loaders;
use crate::startup::init_sqlite_state_db_with_fresh_start_on_corruption;
use crate::startup::install_config_loaders_from_config;
use crate::startup::loader_overrides_with_test_user_config_file;
use crate::startup::test_user_config_file_from_env;
use crate::transport::CHANNEL_CAPACITY;
use crate::transport::RemoteControlPolicy;
use crate::transport::RemoteControlStartConfig;
use crate::transport::TransportEvent;
use crate::transport::acquire_app_server_startup_lock;
use crate::transport::app_server_startup_lock_path;
use crate::transport::auth::policy_from_settings;
use crate::transport::prepare_control_socket_path;
use crate::transport::start_control_socket_acceptor;
use crate::transport::start_remote_control;
use crate::transport::start_stdio_connection;
use crate::transport::start_websocket_acceptor;
use crate::transport::validate_websocket_listener;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_transport::ControlReserveSender;
use codex_core::check_execpolicy_for_warnings;
use codex_core::config::find_codex_home;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimePaths;
use codex_feedback::CodexFeedback;
use codex_protocol::protocol::SessionSource;
use codex_state::log_db;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::error;
use tracing::warn;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

// Keep the original crate-root tracing target when moving the standalone tasks.
const APP_SERVER_LOG_TARGET: &str = module_path!();

mod analytics;
mod connection;
pub mod in_process;
mod shutdown;
#[cfg(debug_assertions)]
mod stall_capture;
mod standalone;
mod startup;
mod stderr_log;
mod transport;

pub use crate::error_code::INPUT_TOO_LARGE_ERROR_CODE;
pub use crate::error_code::INVALID_PARAMS_ERROR_CODE;
pub use crate::transport::AppServerTransport;
pub use crate::transport::RemoteControlStartupMode;
pub use crate::transport::app_server_control_socket_path;
pub use crate::transport::auth::AppServerWebsocketAuthArgs;
pub use crate::transport::auth::AppServerWebsocketAuthSettings;
pub use crate::transport::auth::WebsocketAuthCliMode;
pub use crate::transport::take_remote_control_disabled_env;

const OTEL_SERVICE_NAME: &str = "codex-app-server";

pub use codex_app_server_handlers::PluginStartupTasks;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppServerRuntimeOptions {
    pub plugin_startup_tasks: PluginStartupTasks,
    pub remote_control_startup_mode: RemoteControlStartupMode,
    pub install_shutdown_signal_handler: bool,
    /// Private standalone diagnostic; off for ordinary app-server callers.
    #[cfg(debug_assertions)]
    pub dev_stall_capture: bool,
}

impl Default for AppServerRuntimeOptions {
    fn default() -> Self {
        Self {
            plugin_startup_tasks: PluginStartupTasks::Start,
            remote_control_startup_mode: RemoteControlStartupMode::ResolvePersisted,
            install_shutdown_signal_handler: true,
            #[cfg(debug_assertions)]
            dev_stall_capture: false,
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_main(
    arg0_paths: Arg0DispatchPaths,
    cli_config_overrides: CliConfigOverrides,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    default_analytics_enabled: bool,
    transport: AppServerTransport,
    session_source: SessionSource,
    auth: AppServerWebsocketAuthSettings,
    runtime_options: AppServerRuntimeOptions,
) -> IoResult<()> {
    // The caller observes a retained supervisor rather than owning raw task
    // handles. Dropping this future requests graceful drain, never detaches
    // processor/transport cleanup without a shutdown owner.
    let caller_cancelled = CancellationToken::new();
    let _cancel_on_drop = caller_cancelled.clone().drop_guard();
    let supervised = tokio::spawn(async move {
        let mut otel = None;
        let result = run_main_owned(
            arg0_paths,
            cli_config_overrides,
            loader_overrides,
            strict_config,
            default_analytics_enabled,
            transport,
            session_source,
            auth,
            runtime_options,
            caller_cancelled,
            &mut otel,
        )
        .await;
        // Finish telemetry even when startup or the supervised runtime fails.
        if let Some(otel) = otel {
            let report = otel.shutdown().await;
            if !report.is_complete() {
                warn!(target: "otel_shutdown", ?report, "OpenTelemetry shutdown incomplete");
            }
        }
        result
    })
    .await
    .map_err(|error| std::io::Error::other(format!("app-server supervisor failed: {error}")))
    .and_then(|result| result);
    let normal_drain = match supervised {
        Ok(normal_drain) => normal_drain,
        Err(error) => {
            // The caller reports this error on stderr; queued diagnostics go first.
            stderr_log::flush_on_shutdown();
            return Err(error);
        }
    };
    if normal_drain {
        // Both executable entry points await run_main on the arg0-owned main
        // thread, not the spawned async supervisor.
        codex_protocol::timing::client_probe::seal_after_normal_drain();
        if !codex_protocol::timing::observations::drain_after_normal_shutdown(Duration::from_secs(2)) {
            warn!("runtime observation journal drain was not confirmed");
        }
    }
    stderr_log::flush_on_shutdown();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_main_owned(
    arg0_paths: Arg0DispatchPaths,
    cli_config_overrides: CliConfigOverrides,
    loader_overrides: LoaderOverrides,
    strict_config: bool,
    default_analytics_enabled: bool,
    transport: AppServerTransport,
    session_source: SessionSource,
    auth: AppServerWebsocketAuthSettings,
    runtime_options: AppServerRuntimeOptions,
    caller_cancelled: CancellationToken,
    otel: &mut Option<codex_otel::OtelProvider>,
) -> IoResult<bool> {
    let loader_overrides = loader_overrides_with_test_user_config_file(
        loader_overrides,
        test_user_config_file_from_env(),
    )?;
    let (transport_event_tx, transport_event_rx) =
        ControlReserveSender::<TransportEvent>::channel(codex_app_server_transport::INGRESS_CAPACITY);
    let (outgoing_tx, outgoing_rx) = mpsc::channel::<OutgoingEnvelope>(CHANNEL_CAPACITY);
    let (outbound_control_tx, outbound_control_rx) =
        mpsc::channel::<OutboundControlEvent>(CHANNEL_CAPACITY);

    // Parse CLI overrides once and derive the base Config eagerly so later
    // components do not need to work with raw TOML values.
    let cli_kv_overrides = cli_config_overrides.parse_overrides().map_err(|e| {
        std::io::Error::new(
            ErrorKind::InvalidInput,
            format!("error parsing -c overrides: {e}"),
        )
    })?;
    let codex_home = tokio::task::spawn_blocking(find_codex_home)
        .await
        .map_err(std::io::Error::other)??;
    codex_protocol::timing::observations::configure_process(codex_home.as_path());
    #[cfg(debug_assertions)]
    let stall_capture = if runtime_options.dev_stall_capture {
        if !matches!(&transport, AppServerTransport::Stdio)
            || runtime_options.remote_control_startup_mode != RemoteControlStartupMode::DisabledEphemeral
        {
            return Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "dev stall capture requires stdio and disabled remote control",
            ));
        }
        Some(stall_capture::Capture::start(codex_home.as_path())?)
    } else {
        None
    };
    let ignore_user_config = loader_overrides.ignore_user_config;
    let config_manager = ConfigManager::new(
        codex_home.to_path_buf(),
        cli_kv_overrides.clone(),
        loader_overrides,
        strict_config,
        Default::default(),
        arg0_paths.clone(),
        Arc::new(NoopThreadConfigLoader),
    );
    let mut config_warnings = Vec::new();
    // Startup config keeps the launch directory's project context; threadless
    // `load_latest_config(None)` requests are global.
    let startup_cwd = std::env::current_dir().ok();
    let bootstrap = match config_manager
        .load_latest_config(startup_cwd.clone())
        .await
    {
        Ok(config) => {
            let auth_manager = install_config_loaders_from_config(&config_manager, &config).await;
            Some((config, auth_manager))
        }
        Err(err) => {
            warn!(
                error = %err,
                "failed to preload startup config; managed config loaders will use the effective startup configuration if startup continues"
            );
            // Non-strict startup reports the configuration error below and falls back to
            // defaults. The effective startup config still installs loader handles before
            // request processing starts, so a preload failure does not leave the manager
            // permanently on the bootstrap no-op loaders.
            None
        }
    };
    let (config, auth_manager, config_resolved) = match config_manager
        .load_latest_config(startup_cwd)
        .await
    {
        Ok(config) => {
            let auth_manager =
                finish_startup_config_loaders(&config_manager, &config, bootstrap).await;
            (config, auth_manager, true)
        }
        Err(err) => {
            if strict_config {
                return Err(err);
            }

            drop(bootstrap);
            let message = config_warning_from_error("Invalid configuration; using defaults.", &err);
            config_warnings.push(message);
            let default_config = config_manager.load_default_config().await.map_err(|e| {
                std::io::Error::new(
                    ErrorKind::InvalidData,
                    format!("error loading default config after config error: {e}"),
                )
            })?;
            let auth_manager =
                install_config_loaders_from_config(&config_manager, &default_config).await;
            (default_config, auth_manager, false)
        }
    };

    #[cfg(debug_assertions)]
    if stall_capture.is_some()
        && config.sqlite_home.canonicalize()? != codex_home.as_path().canonicalize()?
    {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            "dev stall capture requires SQLite state in the private CODEX_HOME",
        ));
    }

    set_default_client_residency_requirement(config.enforce_residency.value());

    // Defaults support configuration repair, not permission to bypass unresolved policy.
    let remote_control_policy = if !config_resolved {
        RemoteControlPolicy::Unresolved
    } else if config
            .config_layer_stack
            .requirements()
            .allow_remote_control
            .as_ref()
            .is_some_and(|requirement| !requirement.value)
    {
        RemoteControlPolicy::DisabledByRequirements
    } else {
        RemoteControlPolicy::Allowed
    };
    let remote_control_startup_mode = runtime_options.remote_control_startup_mode;
    let remote_control_explicitly_requested =
        remote_control_startup_mode == RemoteControlStartupMode::EnabledEphemeral;
    // A local listener can keep the process available for configuration repair
    // without admitting Remote. With no local transport, unresolved policy
    // still cannot satisfy startup admission.
    if remote_control_explicitly_requested
        && (remote_control_policy == RemoteControlPolicy::DisabledByRequirements
            || (remote_control_policy == RemoteControlPolicy::Unresolved
                && matches!(&transport, AppServerTransport::Off)))
    {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            if remote_control_policy == RemoteControlPolicy::Unresolved {
                "remote-control policy could not be resolved from the startup configuration"
            } else {
                "remote control is disabled by managed requirements"
            },
        ));
    }

    let mut websocket_auth_policy = match &transport {
        AppServerTransport::WebSocket { bind_address } => {
            let policy = tokio::task::spawn_blocking(move || policy_from_settings(&auth))
                .await
                .map_err(std::io::Error::other)??;
            validate_websocket_listener(*bind_address, &policy)?;
            Some(policy)
        }
        _ => None,
    };

    let local_runtime_paths =
        ExecServerRuntimePaths::from_optional_path(arg0_paths.codex_self_exe.clone())?;
    let environment_manager = Arc::new(EnvironmentManager::local(local_runtime_paths));

    *otel = codex_core::otel_init::build_provider_async(
        &config,
        env!("CARGO_PKG_VERSION"),
        Some(OTEL_SERVICE_NAME),
        default_analytics_enabled,
    )
    .await
    .map_err(|e| {
        std::io::Error::new(
            ErrorKind::InvalidData,
            format!("error loading otel config: {e}"),
        )
    })?;
    codex_core::otel_init::record_process_start(otel.as_ref(), OTEL_SERVICE_NAME);
    codex_core::otel_init::install_sqlite_telemetry(otel.as_ref(), OTEL_SERVICE_NAME);
    // Admission shares one budget, with signal supervision already active while
    // waiting. Native control-socket bind is retired under the startup locks
    // if admission is refused while Winsock is still completing it.
    let startup_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let startup_cancellation = caller_cancelled.clone();
    let startup_signal = async move {
        tokio::select! {
            _ = startup_cancellation.cancelled() => {}
            _ = startup_shutdown_signal(tokio::signal::ctrl_c()),
                if runtime_options.install_shutdown_signal_handler => {}
        }
    };
    tokio::pin!(startup_signal);
    let unix_socket_startup_lock = match &transport {
        AppServerTransport::UnixSocket { socket_path } => {
            let startup_lock_path = app_server_startup_lock_path(&codex_home)?;
            let startup_lock = tokio::select! {
                result = tokio::time::timeout_at(startup_deadline, acquire_app_server_startup_lock(startup_lock_path)) =>
                    result.map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "app-server startup admission timed out"))??,
                _ = &mut startup_signal => return Err(std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")),
            };
            tokio::select! {
                result = tokio::time::timeout_at(startup_deadline, prepare_control_socket_path(socket_path.as_path())) =>
                    result.map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "app-server socket preparation timed out"))??,
                _ = &mut startup_signal => return Err(std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")),
            }
            Some(startup_lock)
        }
        _ => None,
    };
    let state_db_init_result = tokio::select! {
        result = tokio::time::timeout_at(startup_deadline, async {
            #[cfg(debug_assertions)]
            let _wait = stall_capture
                .as_ref()
                .map(|capture| capture.enter(stall_capture::Phase::SqliteAdmission));
            init_sqlite_state_db_with_fresh_start_on_corruption(&config).await
        }) =>
            result.map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "app-server database admission timed out"))?,
        _ = &mut startup_signal => return Err(std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")),
    };
    let state_db_init = match state_db_init_result {
        Ok(state_db_init) => state_db_init,
        Err(err) => {
            return Err(std::io::Error::other(format!(
                "failed to initialize sqlite state runtime under {}: {err:#}",
                config.sqlite_home.display()
            )));
        }
    };
    let state_db = state_db_init.state_db;
    if let Some(recovery_notice) = state_db_init.recovery_notice {
        config_warnings.push(ConfigWarningNotification {
            summary: SQLITE_RECOVERY_CONFIG_WARNING_SUMMARY.to_string(),
            details: Some(recovery_notice.details),
            path: None,
            range: None,
        });
    }

    let execpolicy_warning = tokio::select! {
        result = tokio::time::timeout_at(startup_deadline, check_execpolicy_for_warnings(&config.config_layer_stack)) =>
            result.map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "app-server exec-policy admission timed out"))?,
        _ = &mut startup_signal => return Err(std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")),
    };
    if let Ok(Some(err)) = execpolicy_warning {
        config_warnings.push(exec_policy_config_warning(&err));
    }

    if let Some(warning) = project_config_warning(&config) {
        config_warnings.push(warning);
    }
    for warning in &config.startup_warnings {
        config_warnings.push(ConfigWarningNotification {
            summary: warning.clone(),
            details: None,
            path: None,
            range: None,
        });
    }

    let feedback = CodexFeedback::new();

    let stderr_fmt = stderr_log::layer();

    let feedback_layer = feedback.logger_layer();
    let feedback_metadata_layer = feedback.metadata_layer();
    let log_db = state_db.clone().map(log_db::start);
    let log_db_layer = log_db
        .clone()
        .map(|layer| layer.with_filter(log_db::default_filter()));
    let otel_logger_layer = otel.as_ref().and_then(|o| o.logger_layer());
    let otel_tracing_layer = otel.as_ref().and_then(|o| o.tracing_layer());
    if let Err(error) = tracing_subscriber::registry()
        .with(stderr_fmt)
        .with(feedback_layer)
        .with(feedback_metadata_layer)
        .with(log_db_layer)
        .with(otel_logger_layer)
        .with(otel_tracing_layer)
        .try_init()
        && error.subscriber_installed()
    {
        warn!(%error, "tracing is active without the log bridge");
    }
    for warning in &config_warnings {
        emit_startup_warning(warning);
    }
    let installation_id = tokio::select! {
        result = tokio::time::timeout_at(startup_deadline, async {
            #[cfg(debug_assertions)]
            let _wait = stall_capture
                .as_ref()
                .map(|capture| capture.enter(stall_capture::Phase::InstallationIdentity));
            resolve_installation_id(&config.codex_home).await
        }) =>
            result.map_err(|_| std::io::Error::new(ErrorKind::TimedOut, "app-server identity admission timed out"))??,
        _ = &mut startup_signal => return Err(std::io::Error::new(ErrorKind::Interrupted, "app-server startup cancelled")),
    };
    let transport_shutdown_token = CancellationToken::new();
    let force_shutdown_token = CancellationToken::new();
    let shutdown_timed_out = Arc::new(AtomicBool::new(false));
    let (shutdown_observation_tx, shutdown_observation_rx) =
        oneshot::channel::<futures::future::BoxFuture<'static, bool>>();
    let (normal_drain_tx, normal_drain_rx) = oneshot::channel();
    let (stdio_outbound_drain_tx, stdio_outbound_drain_rx) = oneshot::channel();
    let mut transport_accept_handles = Vec::<JoinHandle<()>>::new();

    let single_client_mode = matches!(&transport, AppServerTransport::Stdio);
    let shutdown_when_no_connections = single_client_mode;
    // Startup may have registered Ctrl-C even for stdio. Keep ownership in
    // steady state instead of leaving Tokio's process-wide listener unserviced.
    let graceful_signal_restart_enabled = runtime_options.install_shutdown_signal_handler;
    let mut app_server_client_name_rx = None;
    let mut stdio_transport_drain_rx = None;

    match &transport {
        AppServerTransport::Stdio => {
            let (stdio_client_name_tx, stdio_client_name_rx) = oneshot::channel::<String>();
            app_server_client_name_rx = Some(stdio_client_name_rx);
            stdio_transport_drain_rx = Some(
                start_stdio_connection(
                    transport_event_tx.clone(),
                    &mut transport_accept_handles,
                    stdio_client_name_tx,
                    transport_shutdown_token.clone(),
                )
                .await?,
            );
        }
        AppServerTransport::UnixSocket { socket_path } => {
            let accept_handle = start_control_socket_acceptor(
                socket_path.clone(),
                transport_event_tx.clone(),
                transport_shutdown_token.clone(),
                startup_deadline,
                startup_signal.as_mut(),
            )
            .await?;
            transport_accept_handles.push(accept_handle);
        }
        AppServerTransport::WebSocket { bind_address } => {
            let accept_handle = start_websocket_acceptor(
                *bind_address,
                transport_event_tx.clone(),
                transport_shutdown_token.clone(),
                websocket_auth_policy.take().ok_or_else(|| {
                    std::io::Error::other(
                        "websocket auth policy was not resolved during startup preflight",
                    )
                })?,
            )
            .await?;
            transport_accept_handles.push(accept_handle);
        }
        AppServerTransport::Off => {}
    }
    drop(unix_socket_startup_lock);

    let finish_startup_failure = async |error, outbound, transport_handles| {
        let result = finish_runtime_task_groups(
            RuntimeTaskOwners::StartupFailed { error, outbound },
            transport_shutdown_token.clone(),
            transport_handles,
            force_shutdown_token.clone(),
            Arc::clone(&shutdown_timed_out),
            std::future::pending(),
        )
        .await;
        result.map(|()| false)
    };

    let remote_control_enabled = remote_control_policy == RemoteControlPolicy::Allowed
        && remote_control_explicitly_requested
        && state_db.is_some();
    if remote_control_explicitly_requested && state_db.is_none() {
        error!("remote control disabled because sqlite state db is unavailable");
    }
    let no_local_transport = transport_accept_handles.is_empty();
    if no_local_transport
        && remote_control_startup_mode != RemoteControlStartupMode::ResolvePersisted
        && !remote_control_enabled
    {
        return Err(std::io::Error::new(
            ErrorKind::InvalidInput,
            if remote_control_policy == RemoteControlPolicy::DisabledByRequirements {
                "no transport configured; remote control disabled by managed requirements"
            } else if remote_control_explicitly_requested && state_db.is_none() {
                "no transport configured; remote control disabled because sqlite state db is unavailable"
            } else {
                "no transport configured; use --listen or enable remote control"
            },
        ));
    }

    codex_app_server_handlers::record_native_capture_admission(
        &config,
        codex_app_server_handlers::NativeCaptureAdmission {
            transport: &transport,
            remote_control_mode: remote_control_startup_mode,
            remote_control_policy,
            config_resolved,
            state_db_available: state_db.is_some(),
            ignore_user_config,
            start_plugins: runtime_options.plugin_startup_tasks == PluginStartupTasks::Start,
            default_analytics_enabled,
        },
        startup_deadline,
    )
    .await;

    let remote_control_start = start_remote_control(
        RemoteControlStartConfig {
            remote_control_url: config.chatgpt_base_url.clone(),
            installation_id: installation_id.clone(),
            policy: remote_control_policy,
            http_client_factory: config.http_client_factory(),
        },
        state_db.clone(),
        auth_manager.clone(),
        transport_event_tx.clone(),
        transport_shutdown_token.clone(),
        app_server_client_name_rx,
        remote_control_startup_mode,
    )
    .await;
    let (remote_control_accept_handle, remote_control_handle) = match remote_control_start {
        Ok(owners) => owners,
        Err(error) => {
            drop(transport_event_rx);
            return finish_startup_failure(error, None, transport_accept_handles).await;
        }
    };
    transport_accept_handles.push(remote_control_accept_handle);
    if no_local_transport
        && remote_control_startup_mode == RemoteControlStartupMode::ResolvePersisted
    {
        let admission = tokio::select! {
            // Prefer a ready cutoff over a ready preference; clean up the spawned task below.
            biased;
            _ = &mut startup_signal => Err(std::io::Error::new(
                ErrorKind::Interrupted,
                "app-server startup cancelled",
            )),
            _ = tokio::time::sleep_until(startup_deadline) => Err(std::io::Error::new(
                ErrorKind::TimedOut,
                "app-server remote control preference admission timed out",
            )),
            result = remote_control_handle.resolve_persisted_preference(/*app_server_client_name*/ None) => {
                if tokio::time::Instant::now() >= startup_deadline {
                    Err(std::io::Error::new(
                        ErrorKind::TimedOut,
                        "app-server remote control preference admission timed out",
                    ))
                } else {
                    match result {
                        Ok(true) => Ok(()),
                        result => {
                            if let Err(err) = result {
                                warn!("failed to resolve persisted remote control preference: {err}");
                            }
                            Err(std::io::Error::new(
                                ErrorKind::InvalidInput,
                                if remote_control_policy == RemoteControlPolicy::DisabledByRequirements {
                                    "no transport configured; remote control disabled by managed requirements"
                                } else {
                                    "no transport configured; use --listen or enable remote control"
                                },
                            ))
                        }
                    }
                }
            }
        };
        if let Err(error) = admission {
            drop(transport_event_rx);
            return finish_startup_failure(error, None, transport_accept_handles).await;
        }
    }
    config_manager.bind_remote_control_handle(remote_control_handle.clone());
    transport_accept_handles.push(tokio::spawn(
        config_manager
            .clone()
            .recheck_requirements_after_identity_completion(
                Arc::clone(&auth_manager),
                config.chatgpt_base_url.clone(),
                config.http_client_factory(),
                transport_shutdown_token.clone(),
            ),
    ));

    let outbound_handle = spawn_outbound_router(
        outbound_control_rx,
        outgoing_rx,
        stdio_outbound_drain_tx,
    );

    let processor_handle = {
        let shutdown_timed_out = Arc::clone(&shutdown_timed_out);
        let backfill_state_db = state_db.clone();
        let auth_manager = Arc::clone(&auth_manager);
        let analytics_events_client =
            analytics_events_client_from_config(Arc::clone(&auth_manager), &config);
        let outgoing_message_sender = Arc::new(
            OutgoingMessageSender::new(outgoing_tx, analytics_events_client.clone())
                .with_delivery_shutdown(force_shutdown_token.clone()),
        );
        let initialize_notification_sender = outgoing_message_sender.clone();
        let outbound_control_tx = outbound_control_tx;
        let processor_args = MessageProcessorArgs {
            outgoing: outgoing_message_sender,
            analytics_events_client,
            arg0_paths,
            config: Arc::new(config),
            config_manager,
            environment_manager,
            feedback: feedback.clone(),
            log_db,
            state_db: state_db.clone(),
            config_warnings,
            session_source,
            auth_manager,
            installation_id,
            rpc_transport: analytics_rpc_transport(&transport),
            remote_control_handle: Some(remote_control_handle.clone()),
            plugin_startup_tasks: runtime_options.plugin_startup_tasks,
        };
        let processor = match tokio::task::spawn_blocking(move || {
            Arc::new(MessageProcessor::new(processor_args))
        })
        .await
        {
            Ok(processor) => processor,
            Err(error) => {
                drop(transport_event_rx);
                drop(outbound_control_tx);
                drop(initialize_notification_sender);
                return finish_startup_failure(
                    std::io::Error::other(error),
                    Some(outbound_handle),
                    transport_accept_handles,
                )
                .await;
            }
        };
        ProcessorTask {
            processor,
            initialize_notification_sender,
            transport,
            transport_event_rx,
            outbound_control_tx,
            remote_control_handle: &remote_control_handle,
            backfill_state_db,
            single_client_mode,
            shutdown_when_no_connections,
            graceful_signal_restart_enabled,
            caller_cancelled,
            transport_shutdown_token: &transport_shutdown_token,
            force_shutdown_token: &force_shutdown_token,
            shutdown_timed_out,
            shutdown_observation_tx,
            normal_drain_tx,
        }
        .spawn()
    };

    drop(transport_event_tx);

    let task_result = finish_runtime_task_groups(
        RuntimeTaskOwners::Running {
            processor: processor_handle,
            outbound: outbound_handle,
        },
        transport_shutdown_token,
        transport_accept_handles,
        force_shutdown_token,
        shutdown_timed_out,
        async {
            match shutdown_observation_rx.await {
                Ok(observation) => observation.await,
                // Processor failure already has its own failure-drain bound.
                Err(_) => std::future::pending().await,
            }
        },
    )
    .await;

    task_result?;
    Ok(match normal_drain_rx.await.ok().flatten() {
        Some(NormalDrain::Restart) => true,
        Some(NormalDrain::Stdio(connection_id)) => {
            // The owners have joined, so these positive-only receipts cannot
            // wait for another producer. Match this runtime's native generation.
            if let Some(transport_drain) = stdio_transport_drain_rx {
                transport_drain.await.ok() == Some(connection_id)
                    && stdio_outbound_drain_rx.await.ok() == Some(connection_id)
            } else {
                false
            }
        }
        None => false,
    })
}
