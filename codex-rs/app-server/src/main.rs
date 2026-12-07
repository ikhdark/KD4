#![recursion_limit = "256"]

use clap::Parser;
use codex_app_server::AppServerRuntimeOptions;
use codex_app_server::AppServerTransport;
use codex_app_server::AppServerWebsocketAuthArgs;
use codex_app_server::run_main;
use codex_arg0::Arg0DispatchPaths;
use codex_arg0::arg0_dispatch_or_else;
use codex_arg0::exit_on_runtime_retirement_failure;
use codex_config::LoaderOverrides;
use codex_protocol::protocol::SessionSource;
use codex_utils_cli::CliConfigOverrides;

#[derive(Debug, Parser)]
#[command(version = codex_utils_build_info::CODEX_VERSION)]
struct AppServerArgs {
    #[command(flatten)]
    config_overrides: CliConfigOverrides,

    /// Transport endpoint URL. Supported values: `stdio://` (default),
    /// `unix://`, `unix://PATH`, `ws://IP:PORT`, `off`.
    #[arg(
        long = "listen",
        value_name = "URL",
        default_value = AppServerTransport::DEFAULT_LISTEN_URL
    )]
    listen: AppServerTransport,

    /// Session source used to derive product restrictions and metadata.
    #[arg(
        long = "session-source",
        value_name = "SOURCE",
        default_value = "vscode",
        value_parser = SessionSource::from_startup_arg
    )]
    session_source: SessionSource,

    #[command(flatten)]
    auth: AppServerWebsocketAuthArgs,

    /// Fail if config.toml contains unknown configuration fields.
    #[arg(long = "strict-config", default_value_t = false)]
    strict_config: bool,

    /// Enable remote control for this app-server process without changing persistence.
    #[arg(long = "remote-control", hide = true)]
    remote_control: bool,

    /// Arm one content-free stall sample for 90 seconds (private stdio dev only).
    /// Run from a private CODEX_HOME subdirectory next to this executable.
    /// At most one record is written to a new stall-capture.jsonl.
    #[cfg(debug_assertions)]
    #[arg(long, conflicts_with = "remote_control")]
    dev_stall_capture: bool,
}

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        let mut args = std::env::args_os().skip(1);
        if args.next().is_some_and(|arg| arg == "--codex-managed-write-child") {
            std::process::exit(codex_exec_server::managed_write::run(args));
        }
    }
    // SAFETY: This binary has not started any threads or invoked runtime code.
    let remote_control_disabled = unsafe { codex_app_server::take_remote_control_disabled_env() };
    let run = move |arg0_paths: Arg0DispatchPaths| async move {
        let AppServerArgs {
            config_overrides,
            listen,
            session_source,
            auth,
            strict_config,
            remote_control,
            #[cfg(debug_assertions)]
            dev_stall_capture,
        } = AppServerArgs::parse();
        let loader_overrides = LoaderOverrides::default();
        let transport = listen;
        let auth = auth.try_into_settings()?;
        #[cfg(debug_assertions)]
        let remote_control_disabled = remote_control_disabled || dev_stall_capture;
        let runtime_options = AppServerRuntimeOptions {
            #[cfg(debug_assertions)]
            dev_stall_capture,
            remote_control_startup_mode: match (remote_control, remote_control_disabled) {
                (true, _) => codex_app_server::RemoteControlStartupMode::EnabledEphemeral,
                (false, true) => codex_app_server::RemoteControlStartupMode::DisabledEphemeral,
                (false, false) => codex_app_server::RemoteControlStartupMode::ResolvePersisted,
            },
            ..Default::default()
        };

        run_main(
            arg0_paths,
            config_overrides,
            loader_overrides,
            strict_config,
            /*default_analytics_enabled*/ false,
            transport,
            session_source,
            auth,
            runtime_options,
        )
        .await?;
        Ok(())
    };
    // SAFETY: No threads have started; `run` executes after startup is complete.
    exit_on_runtime_retirement_failure(unsafe { arg0_dispatch_or_else(run) })
}


