use clap::Args;
use clap::Parser;
use codex_arg0::Arg0DispatchPaths;
use codex_config::LoaderOverrides;
use codex_core::config::find_codex_home_async;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;
use std::path::PathBuf;

use crate::RootOptions;
use crate::parse_socket_path;
use crate::reject_strict_config_for_unsupported_subcommand;

#[derive(Debug, Parser)]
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

    /// Controls whether analytics are enabled by default.
    ///
    /// Analytics are disabled by default for app-server. Users have to explicitly opt in
    /// via the `analytics` section in the config.toml file.
    ///
    /// However, for first-party use cases like the VSCode IDE extension, we default analytics
    /// to be enabled by default by setting this flag. Users can still opt out by setting this
    /// in their config.toml:
    ///
    /// ```toml
    /// [analytics]
    /// enabled = false
    /// ```
    ///
    /// See https://developers.openai.com/codex/config-advanced/#metrics for more details.
    #[arg(long = "analytics-default-enabled")]
    analytics_default_enabled: bool,

    #[command(flatten)]
    auth: codex_app_server::AppServerWebsocketAuthArgs,
}

#[derive(Debug, clap::Subcommand)]
#[allow(clippy::enum_variant_names)]
pub(super) enum AppServerSubcommand {
    /// Proxy stdio bytes to the running app-server control socket.
    Proxy(AppServerProxyCommand),

    /// [experimental] Generate TypeScript bindings for the app server protocol.
    GenerateTs(GenerateTsCommand),

    /// [experimental] Generate JSON Schema for the app server protocol.
    GenerateJsonSchema(GenerateJsonSchemaCommand),

    /// [internal] Generate internal JSON Schema artifacts for Codex tooling.
    #[clap(hide = true)]
    GenerateInternalJsonSchema(GenerateInternalJsonSchemaCommand),
}

#[derive(Debug, Args)]
pub(super) struct AppServerProxyCommand {
    /// Path to the app-server Unix domain socket to connect to.
    #[arg(long = "sock", value_name = "SOCKET_PATH", value_parser = parse_socket_path)]
    socket_path: Option<AbsolutePathBuf>,
}

#[derive(Debug, Args)]
pub(super) struct GenerateTsCommand {
    /// Output directory where .ts files will be written
    #[arg(short = 'o', long = "out", value_name = "DIR")]
    out_dir: PathBuf,

    /// Optional path to the Prettier executable to format generated files
    #[arg(short = 'p', long = "prettier", value_name = "PRETTIER_BIN")]
    prettier: Option<PathBuf>,

    /// Include experimental methods and fields in the generated output
    #[arg(long = "experimental", default_value_t = false)]
    experimental: bool,
}

#[derive(Debug, Args)]
pub(super) struct GenerateJsonSchemaCommand {
    /// Output directory where the schema bundle will be written
    #[arg(short = 'o', long = "out", value_name = "DIR")]
    out_dir: PathBuf,

    /// Include experimental methods and fields in the generated output
    #[arg(long = "experimental", default_value_t = false)]
    experimental: bool,
}

#[derive(Debug, Args)]
pub(super) struct GenerateInternalJsonSchemaCommand {
    /// Output directory where internal JSON Schema artifacts will be written
    #[arg(short = 'o', long = "out", value_name = "DIR")]
    out_dir: PathBuf,
}

pub(super) async fn run(
    app_server_cli: AppServerCommand,
    root: &RootOptions,
    root_config_overrides: CliConfigOverrides,
    arg0_paths: &Arg0DispatchPaths,
    remote_control_disabled: bool,
) -> anyhow::Result<()> {
    validate_app_server_options(root, &app_server_cli)?;
    let AppServerCommand {
        subcommand,
        strict_config: app_server_strict_config,
        listen,
        stdio,
        remote_control,
        analytics_default_enabled,
        auth,
    } = app_server_cli;
    let strict_config = app_server_strict_config || root.strict_config;
    reject_strict_config_for_app_server_subcommand(strict_config, subcommand.as_ref())?;
    match subcommand {
        None => {
            let transport = app_server_transport(listen, stdio);
            let auth = auth.try_into_settings()?;
            let runtime_options = codex_app_server::AppServerRuntimeOptions {
                remote_control_startup_mode: match (remote_control, remote_control_disabled)
                {
                    (true, _) => {
                        codex_app_server::RemoteControlStartupMode::EnabledEphemeral
                    }
                    (false, true) => {
                        codex_app_server::RemoteControlStartupMode::DisabledEphemeral
                    }
                    (false, false) => {
                        codex_app_server::RemoteControlStartupMode::ResolvePersisted
                    }
                },
                ..Default::default()
            };
            codex_app_server::run_main(
                arg0_paths.clone(),
                root_config_overrides,
                LoaderOverrides::default(),
                strict_config,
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
        Some(AppServerSubcommand::GenerateTs(gen_cli)) => {
            let options = codex_app_server_protocol_schema::GenerateTsOptions {
                experimental_api: gen_cli.experimental,
                ..Default::default()
            };
            codex_app_server_protocol_schema::generate_ts_with_options(
                &gen_cli.out_dir,
                gen_cli.prettier.as_deref(),
                options,
            )?;
        }
        Some(AppServerSubcommand::GenerateJsonSchema(gen_cli)) => {
            codex_app_server_protocol_schema::generate_json_with_experimental(
                &gen_cli.out_dir,
                gen_cli.experimental,
            )?;
        }
        Some(AppServerSubcommand::GenerateInternalJsonSchema(gen_cli)) => {
            codex_app_server_protocol_schema::generate_internal_json_schema(&gen_cli.out_dir)?;
        }
    }
    Ok(())
}

fn reject_strict_config_for_app_server_subcommand(
    strict_config: bool,
    subcommand: Option<&AppServerSubcommand>,
) -> anyhow::Result<()> {
    if subcommand.is_none() {
        return Ok(());
    }
    reject_strict_config_for_unsupported_subcommand(
        strict_config,
        app_server_subcommand_name(subcommand),
    )
}

fn validate_app_server_options(root: &RootOptions, command: &AppServerCommand) -> anyhow::Result<()> {
    let unsupported_root_option = if root.model.is_some() {
        Some(("--model", "use `-c model=...` to set the server-wide default"))
    } else if root.cwd.is_some() {
        Some((
            "--cd",
            "launch from the intended directory or specify `cwd` in the client request",
        ))
    } else {
        None
    };
    if let Some((flag, hint)) = unsupported_root_option {
        let name = app_server_subcommand_name(command.subcommand.as_ref());
        if command.subcommand.is_none() {
            anyhow::bail!("`{flag}` is not supported for `codex {name}`; {hint}");
        }
        anyhow::bail!("`{flag}` is not supported for `codex {name}`");
    }

    let Some(subcommand) = command.subcommand.as_ref() else {
        return Ok(());
    };
    let option = if command.listen.is_some() {
        Some("--listen")
    } else if command.stdio {
        Some("--stdio")
    } else if command.remote_control {
        Some("--remote-control")
    } else if command.analytics_default_enabled {
        Some("--analytics-default-enabled")
    } else if command.auth != codex_app_server::AppServerWebsocketAuthArgs::default() {
        Some("websocket authentication options")
    } else {
        None
    };
    if let Some(option) = option {
        anyhow::bail!(
            "`{option}` is only supported when running `codex app-server` without a tooling subcommand; it does not apply to `codex {}`",
            app_server_subcommand_name(Some(subcommand))
        );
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

pub(super) fn app_server_subcommand_name(subcommand: Option<&AppServerSubcommand>) -> &'static str {
    match subcommand {
        None => "app-server",
        Some(AppServerSubcommand::Proxy(_)) => "app-server proxy",
        Some(AppServerSubcommand::GenerateTs(_)) => "app-server generate-ts",
        Some(AppServerSubcommand::GenerateJsonSchema(_)) => "app-server generate-json-schema",
        Some(AppServerSubcommand::GenerateInternalJsonSchema(_)) => {
            "app-server generate-internal-json-schema"
        }
    }
}
