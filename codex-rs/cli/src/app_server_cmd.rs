use clap::Args;
use clap::Parser;
use codex_config::LoaderOverrides;
use codex_core::config::find_codex_home_async;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;

#[derive(Debug, Parser)]
#[command(args_conflicts_with_subcommands = true)]
pub(super) struct AppServerCommand {
    /// Omit to run the app server; specify a subcommand for tooling.
    #[command(subcommand)]
    pub(super) subcommand: Option<AppServerSubcommand>,

    /// Error out when config.toml contains fields that are not recognized by this version of Codex.
    #[arg(long = "strict-config", default_value_t = false)]
    strict_config: bool,

    /// Transport endpoint URL. Supported values: `stdio://` (default),
    /// `unix://`, `unix://PATH`, `ws://IP:PORT`, `off`.
    #[arg(long = "listen", value_name = "URL")]
    listen: Option<codex_app_server::AppServerTransport>,

    /// Use stdio as the transport (equivalent to `--listen stdio://`).
    #[arg(long = "stdio", conflicts_with = "listen")]
    stdio: bool,

    /// Enable remote control for this app-server process without changing persistence.
    #[arg(long = "remote-control", hide = true)]
    remote_control: bool,

    /// Send the built-in OpenAI metrics unless config.toml sets `analytics.enabled = false`.
    ///
    /// This does not turn on app-server usage events. Those are sent only when config.toml
    /// sets `analytics.enabled = true`.
    #[arg(long = "analytics-default-enabled")]
    analytics_default_enabled: bool,

    #[command(flatten)]
    auth: codex_app_server::AppServerWebsocketAuthArgs,
}

#[derive(Debug, clap::Subcommand)]
pub(super) enum AppServerSubcommand {
    /// Proxy stdio bytes to the running app-server control socket.
    Proxy(AppServerProxyCommand),
}

#[derive(Debug, Args)]
pub(super) struct AppServerProxyCommand {
    /// Path to the app-server Unix domain socket to connect to.
    #[arg(long = "sock", value_name = "SOCKET_PATH", value_parser = parse_socket_path)]
    socket_path: Option<AbsolutePathBuf>,
}

fn parse_socket_path(raw: &str) -> Result<AbsolutePathBuf, String> {
    AbsolutePathBuf::relative_to_current_dir(raw)
        .map_err(|err| format!("failed to resolve socket path `{raw}`: {err}"))
}

pub(super) async fn run(
    app_server_cli: AppServerCommand,
    root_strict_config: bool,
    root_config_overrides: CliConfigOverrides,
) -> anyhow::Result<()> {
    let AppServerCommand {
        subcommand,
        strict_config,
        listen,
        stdio,
        remote_control,
        analytics_default_enabled,
        auth,
    } = app_server_cli;
    match subcommand {
        None => {
            let transport = app_server_transport(listen, stdio);
            let auth = auth.try_into_settings()?;
            let runtime_options = codex_app_server::AppServerRuntimeOptions {
                remote_control_startup_mode: if remote_control {
                    codex_app_server::RemoteControlStartupMode::EnabledEphemeral
                } else {
                    codex_app_server::RemoteControlStartupMode::ResolvePersisted
                },
                #[cfg(debug_assertions)]
                dev_stall_capture: false,
            };
            codex_app_server::run_main(
                root_config_overrides,
                LoaderOverrides::default(),
                strict_config || root_strict_config,
                analytics_default_enabled,
                transport,
                codex_protocol::protocol::SessionSource::VSCode,
                auth,
                runtime_options,
            )
            .await?;
        }
        Some(AppServerSubcommand::Proxy(proxy_cli)) => {
            let socket_path = match proxy_cli.socket_path {
                Some(socket_path) => socket_path,
                None => {
                    let codex_home = find_codex_home_async().await?;
                    codex_app_server::app_server_control_socket_path(&codex_home)?
                }
            };
            codex_stdio_to_uds::run(socket_path.as_path()).await?;
        }
    }
    Ok(())
}

fn app_server_transport(
    listen: Option<codex_app_server::AppServerTransport>,
    stdio: bool,
) -> codex_app_server::AppServerTransport {
    if stdio {
        codex_app_server::AppServerTransport::Stdio
    } else {
        listen.unwrap_or(codex_app_server::AppServerTransport::Stdio)
    }
}
