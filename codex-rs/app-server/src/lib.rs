//! Standalone startup owns the router and processor until both have drained.
//! Embedded clients use `in_process` and share the same request handlers.

#![recursion_limit = "256"]
#![deny(clippy::print_stdout, clippy::print_stderr)]

use codex_app_server_config::config_manager;
use codex_app_server_config::config_warnings::exec_policy_config_warning;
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
use crate::shutdown::RuntimeTaskOwners;
use crate::shutdown::finish_runtime_task_groups;
use crate::shutdown::normal_drain_completed;
use crate::standalone::ProcessorTask;
use crate::startup::SQLITE_RECOVERY_CONFIG_WARNING_SUMMARY;
use crate::startup::admission_window::AdmissionWindow;
use crate::startup::config_warnings::collect_config_warnings;
use crate::startup::effective_config::EffectiveConfig;
use crate::startup::effective_config::load_effective_config;
use crate::startup::emit_startup_warning;
use crate::startup::init_sqlite_state_db_with_fresh_start_on_corruption;
use crate::startup::loader_overrides_with_test_user_config_file;
use crate::startup::local_listener::LocalListener;
use crate::startup::local_listener::prepare_control_socket;
use crate::startup::local_listener::resolve_websocket_auth;
use crate::startup::local_listener::start_local_listener;
use crate::startup::remote_admission::RemoteControlAdmission;
use crate::startup::test_user_config_file_from_env;
use crate::startup::tracing_layers::install_tracing;
use crate::transport::CHANNEL_CAPACITY;
use crate::transport::RemoteControlStartConfig;
use crate::transport::TransportEvent;
use crate::transport::start_remote_control;
use codex_app_server_protocol_types::ConfigWarningNotification;
use codex_app_server_transport::ControlReserveSender;
use codex_core::config::find_codex_home;
use codex_exec_server::EnvironmentManager;
use codex_exec_server::ExecServerRuntimePaths;
use codex_protocol::protocol::SessionSource;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::warn;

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
mod thread_attachment;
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
        if !codex_protocol::timing::observations::drain_after_normal_shutdown(Duration::from_secs(2)) {
            warn!("{}", codex_protocol::timing::observations::JOURNAL_DRAIN_UNCONFIRMED);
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
    let stall_capture = stall_capture::start_if_requested(
        &runtime_options,
        &transport,
        codex_home.as_path(),
    )?;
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
    let EffectiveConfig {
        config,
        auth_manager,
        resolved: config_resolved,
        warnings: mut config_warnings,
    } = load_effective_config(&config_manager, strict_config).await?;

    #[cfg(debug_assertions)]
    if stall_capture.is_some() {
        stall_capture::require_private_sqlite_home(
            config.sqlite_home.as_path(),
            codex_home.as_path(),
        )?;
    }

    set_default_client_residency_requirement(config.enforce_residency.value());

    let remote_control = RemoteControlAdmission::admit_request(
        &config,
        config_resolved,
        runtime_options.remote_control_startup_mode,
        &transport,
    )?;

    let websocket_auth_policy = resolve_websocket_auth(&transport, auth).await?;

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
    let mut startup = AdmissionWindow::open(
        caller_cancelled.clone(),
        runtime_options.install_shutdown_signal_handler,
    );
    let unix_socket_startup_lock =
        prepare_control_socket(&transport, codex_home.as_path(), &mut startup).await?;
    let state_db_init_result = startup
        .admit(
            async {
                #[cfg(debug_assertions)]
                let _wait = stall_capture
                    .as_ref()
                    .map(|capture| capture.enter(stall_capture::Phase::SqliteAdmission));
                init_sqlite_state_db_with_fresh_start_on_corruption(&config).await
            },
            "app-server database admission timed out",
        )
        .await?;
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

    collect_config_warnings(&config, &mut startup, &mut config_warnings).await?;

    let log_db = install_tracing(state_db.as_ref(), otel.as_ref());
    for warning in &config_warnings {
        emit_startup_warning(warning);
    }
    let installation_id = startup
        .admit(
            async {
                #[cfg(debug_assertions)]
                let _wait = stall_capture
                    .as_ref()
                    .map(|capture| capture.enter(stall_capture::Phase::InstallationIdentity));
                resolve_installation_id(&config.codex_home).await
            },
            "app-server identity admission timed out",
        )
        .await??;
    let transport_shutdown_token = CancellationToken::new();
    let force_shutdown_token = CancellationToken::new();
    let shutdown_timed_out = Arc::new(AtomicBool::new(false));
    let (shutdown_observation_tx, shutdown_observation_rx) =
        oneshot::channel::<futures::future::BoxFuture<'static, bool>>();
    let (normal_drain_tx, normal_drain_rx) = oneshot::channel();
    let (stdio_outbound_drain_tx, stdio_outbound_drain_rx) = oneshot::channel();

    let single_client_mode = matches!(&transport, AppServerTransport::Stdio);
    let shutdown_when_no_connections = single_client_mode;
    // Startup may have registered Ctrl-C even for stdio. Keep ownership in
    // steady state instead of leaving Tokio's process-wide listener unserviced.
    let graceful_signal_restart_enabled = runtime_options.install_shutdown_signal_handler;
    let LocalListener {
        accept_handles: mut transport_accept_handles,
        client_name_rx: app_server_client_name_rx,
        stdio_drain_rx: stdio_transport_drain_rx,
    } = start_local_listener(
        &transport,
        websocket_auth_policy,
        &transport_event_tx,
        &transport_shutdown_token,
        &mut startup,
    )
    .await?;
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

    let no_local_transport = transport_accept_handles.is_empty();
    remote_control.require_some_transport(no_local_transport, state_db.is_some())?;

    codex_app_server_handlers::record_native_capture_admission(
        &config,
        codex_app_server_handlers::NativeCaptureAdmission {
            transport: &transport,
            remote_control_mode: remote_control.startup_mode,
            remote_control_policy: remote_control.policy,
            config_resolved,
            state_db_available: state_db.is_some(),
            ignore_user_config,
            start_plugins: runtime_options.plugin_startup_tasks == PluginStartupTasks::Start,
            default_analytics_enabled,
        },
        startup.deadline,
    )
    .await;

    let remote_control_start = start_remote_control(
        RemoteControlStartConfig {
            remote_control_url: config.chatgpt_base_url.clone(),
            installation_id: installation_id.clone(),
            policy: remote_control.policy,
            http_client_factory: config.http_client_factory(),
        },
        state_db.clone(),
        auth_manager.clone(),
        transport_event_tx.clone(),
        transport_shutdown_token.clone(),
        app_server_client_name_rx,
        remote_control.startup_mode,
    )
    .await;
    let (remote_control_accept_handle, remote_control_handle) = match remote_control_start {
        Ok(owners) => owners,
        Err(error) => {
            drop(transport_event_rx);
            return finish_startup_failure(error, None, transport_accept_handles).await;
        }
    };
    transport_accept_handles.push(remote_control_accept_handle.into());
    if no_local_transport
        && remote_control.startup_mode == RemoteControlStartupMode::ResolvePersisted
        && let Err(error) = remote_control
            .admit_saved_preference(&remote_control_handle, &mut startup)
            .await
    {
        drop(transport_event_rx);
        return finish_startup_failure(error, None, transport_accept_handles).await;
    }
    config_manager.bind_remote_control_handle(remote_control_handle.clone());
    let requirements_sync = tokio::spawn(
        config_manager
            .clone()
            .recheck_requirements_after_identity_completion(
                Arc::clone(&auth_manager),
                config.chatgpt_base_url.clone(),
                config.http_client_factory(),
                transport_shutdown_token.clone(),
            ),
    );
    transport_accept_handles.push(requirements_sync.into());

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
    Ok(normal_drain_completed(
        normal_drain_rx,
        stdio_transport_drain_rx,
        stdio_outbound_drain_rx,
    )
    .await)
}
