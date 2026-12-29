//! The command tree and dispatching the selected subcommand.

#![recursion_limit = "256"]

use clap::Parser;
use codex_arg0::arg0_dispatch_or_else_with_pre_runtime;
use codex_arg0::exit_on_runtime_retirement_failure;
use codex_exec::Cli as ExecCli;

use codex_utils_cli::CliConfigOverrides;

#[macro_use]
mod stdout;
mod app_server_cmd;
mod completion_cmd;
mod debug_cmd;
mod doctor;
mod features_cmd;
mod login;
mod marketplace_cmd;
mod mcp_cmd;
mod parse;
mod plugin_cmd;
mod root_options;

use crate::app_server_cmd::AppServerCommand;
use crate::completion_cmd::CompletionCommand;
use crate::completion_cmd::print_completion;
use crate::debug_cmd::DebugCommand;
use crate::debug_cmd::DebugSubcommand;
use crate::debug_cmd::run_debug_models_command;
use crate::debug_cmd::run_debug_prompt_input_command;
use crate::features_cmd::FeaturesCli;
use crate::mcp_cmd::McpCli;
use crate::parse::FeatureToggles;
use crate::parse::parse_multitool_cli;
use crate::plugin_cmd::PluginCli;
use crate::plugin_cmd::PluginSubcommand;
use doctor::DoctorCommand;

use root_options::RootOptions;
use root_options::loader_overrides_for_profile;
use root_options::prepend_config_flags;
use stdout::write_stdout;
use stdout::write_stdout_with;

/// Codex CLI
#[derive(Debug, Parser)]
#[clap(
    author,
    // A bare `version` would embed this crate's Cargo version instead of the
    // shared release-aware version.
    version = codex_utils_build_info::CODEX_VERSION,
    // The executable is sometimes invoked via a platform-specific name like
    // `codex-x86_64-pc-windows-msvc.exe`, but the help output should always use
    // the generic `codex` command name that users run.
    bin_name = "codex",
    subcommand_required = true,
    arg_required_else_help = true,
    override_usage = "codex [OPTIONS] <COMMAND> [ARGS]"
)]
struct MultitoolCli {
    #[clap(flatten)]
    pub config_overrides: CliConfigOverrides,

    #[clap(flatten)]
    pub feature_toggles: FeatureToggles,

    #[clap(flatten)]
    root: RootOptions,

    #[clap(subcommand)]
    subcommand: Subcommand,
}

#[derive(Debug, clap::Subcommand)]
enum Subcommand {
    /// Run Codex non-interactively.
    Exec(ExecCli),

    /// Manage login.
    Login(LoginCommand),

    /// Remove stored authentication credentials.
    Logout(LogoutCommand),

    /// Manage the configured stdio MCP servers.
    Mcp(McpCli),

    /// Manage Codex plugins.
    Plugin(PluginCli),

    /// [experimental] Run the app server or related tooling.
    AppServer(AppServerCommand),

    /// Generate shell completion scripts.
    Completion(CompletionCommand),

    /// Diagnose local Codex installation, config, auth, and runtime health.
    Doctor(DoctorCommand),

    /// Debugging tools.
    Debug(DebugCommand),

    /// List feature flags, or turn one on or off in config.toml.
    Features(FeaturesCli),
}

#[derive(Debug, Parser)]
#[command(args_conflicts_with_subcommands = true)]
struct LoginCommand {
    #[clap(skip)]
    config_overrides: CliConfigOverrides,

    /// Sign in with a one-time code that you enter in any browser.
    #[arg(long = "device-auth")]
    use_device_code: bool,

    /// Experimental: override the OAuth issuer base URL for device sign-in.
    #[arg(
        long = "experimental_issuer",
        value_name = "URL",
        hide = true,
        requires = "use_device_code"
    )]
    issuer_base_url: Option<String>,

    #[command(subcommand)]
    action: Option<LoginSubcommand>,
}

#[derive(Debug, clap::Subcommand)]
enum LoginSubcommand {
    /// Show login status.
    Status,
}

#[derive(Debug, Parser)]
struct LogoutCommand {
    #[clap(skip)]
    config_overrides: CliConfigOverrides,
}

fn main() -> anyhow::Result<()> {
    let prepare_main = || {
        let cli = parse_multitool_cli(std::env::args_os());
        move || cli_main(cli)
    };
    // SAFETY: Process startup is single-threaded. The callback only parses the
    // CLI synchronously before PATH aliases are installed.
    exit_on_runtime_retirement_failure(unsafe {
        arg0_dispatch_or_else_with_pre_runtime(prepare_main)
    })
}

async fn cli_main(cli: MultitoolCli) -> anyhow::Result<()> {
    let MultitoolCli {
        config_overrides: root_config_overrides,
        feature_toggles: _,
        root,
        subcommand,
    } = cli;
    match subcommand {
        Subcommand::Exec(mut exec_cli) => {
            exec_cli.shared.inherit_exec_root_options(&root.shared);
            exec_cli.strict_config |= root.strict_config;
            prepend_config_flags(
                &mut exec_cli.config_overrides,
                root_config_overrides.clone(),
            );
            codex_exec::run_main(exec_cli).await?;
        }
        Subcommand::Mcp(mut mcp_cli) => {
            // Propagate any root-level config overrides (e.g. `-c key=value`).
            prepend_config_flags(&mut mcp_cli.config_overrides, root_config_overrides.clone());
            let loader_overrides = loader_overrides_for_profile(root.config_profile_v2.clone());
            mcp_cli.run(loader_overrides, root.shared.cwd).await?;
        }
        Subcommand::Plugin(plugin_cli) => {
            let PluginCli {
                mut config_overrides,
                subcommand,
            } = plugin_cli;
            prepend_config_flags(&mut config_overrides, root_config_overrides.clone());
            match subcommand {
                PluginSubcommand::Add(args) => {
                    let overrides = config_overrides
                        .parse_overrides()
                        .map_err(anyhow::Error::msg)?;
                    plugin_cmd::run_plugin_add(overrides, args).await?;
                }
                PluginSubcommand::List(args) => {
                    let overrides = config_overrides
                        .parse_overrides()
                        .map_err(anyhow::Error::msg)?;
                    plugin_cmd::run_plugin_list(overrides, args).await?;
                }
                PluginSubcommand::Marketplace(mut marketplace_cli) => {
                    prepend_config_flags(&mut marketplace_cli.config_overrides, config_overrides);
                    marketplace_cli.run().await?;
                }
                PluginSubcommand::Remove(args) => {
                    let overrides = config_overrides
                        .parse_overrides()
                        .map_err(anyhow::Error::msg)?;
                    plugin_cmd::run_plugin_remove(overrides, args).await?;
                }
            }
        }
        Subcommand::AppServer(app_server_cli) => {
            app_server_cmd::run(
                app_server_cli,
                root.strict_config,
                root_config_overrides,
            )
            .await?;
        }
        Subcommand::Login(mut login_cli) => {
            prepend_config_flags(
                &mut login_cli.config_overrides,
                root_config_overrides.clone(),
            );
            match login_cli.action {
                Some(LoginSubcommand::Status) => {
                    login::run_login_status(login_cli.config_overrides).await;
                }
                None => {
                    if login_cli.use_device_code {
                        login::run_login_with_device_code(
                            login_cli.config_overrides,
                            login_cli.issuer_base_url,
                        )
                        .await;
                    } else {
                        login::run_login_with_chatgpt(login_cli.config_overrides).await;
                    }
                }
            }
        }
        Subcommand::Logout(mut logout_cli) => {
            prepend_config_flags(
                &mut logout_cli.config_overrides,
                root_config_overrides.clone(),
            );
            login::run_logout(logout_cli.config_overrides).await;
        }
        Subcommand::Completion(completion_cli) => {
            print_completion(completion_cli)?;
        }
        Subcommand::Doctor(doctor_cli) => {
            doctor::run_doctor(
                doctor_cli,
                root_config_overrides.clone(),
                &root,
            )
            .await?;
        }
        Subcommand::Debug(DebugCommand { subcommand }) => match subcommand {
            DebugSubcommand::Models => {
                run_debug_models_command(root_config_overrides).await?;
            }
            DebugSubcommand::PromptInput(cmd) => {
                run_debug_prompt_input_command(
                    cmd,
                    root_config_overrides,
                    root,
                )
                .await?;
            }
            DebugSubcommand::RunTurn(cmd) => {
                debug_cmd::run_debug_run_turn_command(cmd, root_config_overrides).await?;
            }
        },
        Subcommand::Features(FeaturesCli { sub }) => {
            features_cmd::run(sub, root_config_overrides).await?;
        }
    }

    Ok(())
}
