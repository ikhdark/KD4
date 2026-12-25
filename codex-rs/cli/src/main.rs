//! The command tree and dispatching the selected subcommand.

#![recursion_limit = "256"]

use clap::Parser;
use codex_arg0::Arg0DispatchPaths;
use codex_arg0::arg0_dispatch_or_else_with_pre_runtime;
use codex_arg0::exit_on_runtime_retirement_failure;
use codex_chatgpt::apply_command::ApplyCommand;
use codex_chatgpt::apply_command::run_apply_command;
use codex_cli::run_login_status;
use codex_cli::run_login_with_chatgpt;
use codex_cli::run_login_with_device_code;
use codex_cli::run_logout;
use codex_exec::Cli as ExecCli;
use codex_execpolicy::ExecPolicyCheckCommand;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::CliConfigOverrides;
use std::path::PathBuf;

#[macro_use]
mod stdout;
mod app_cmd;
mod app_server_cmd;
mod completion_cmd;
mod debug_cmd;
mod desktop_app;
mod doctor;
mod features_cmd;
mod marketplace_cmd;
mod mcp_cmd;
mod parse;
mod plugin_cmd;
mod root_options;
mod sandbox_setup;
mod task_usage;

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
use root_options::inherit_exec_root_options;
use root_options::loader_overrides_for_profile;
use root_options::prepend_config_flags;
use root_options::profile_v2_for_subcommand;
use root_options::reject_root_strict_config_for_subcommand;
use root_options::reject_strict_config_for_unsupported_subcommand;
use stdout::write_stdout;
use stdout::write_stdout_with;

/// Codex CLI
#[derive(Debug, Parser)]
#[clap(
    author,
    // A bare `version` would embed this crate's Cargo version instead of the
    // shared release-aware version.
    version = codex_utils_build_info::CODEX_VERSION,
    // Root option requirements are validated after subcommand routing.
    subcommand_negates_reqs = true,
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
    subcommand: Option<Subcommand>,
}

#[derive(Debug, clap::Subcommand)]
enum Subcommand {
    /// Run Codex non-interactively.
    Exec(ExecCli),

    /// Manage login.
    Login(LoginCommand),

    /// Remove stored authentication credentials.
    Logout(LogoutCommand),

    /// Manage stdio MCP subprocesses for Codex.
    Mcp(McpCli),

    /// Manage Codex plugins.
    Plugin(PluginCli),

    /// [experimental] Run the app server or related tooling.
    AppServer(AppServerCommand),

    /// Launch the Codex desktop app (opens the app installer if missing).
    App(app_cmd::AppCommand),

    /// Generate shell completion scripts.
    Completion(CompletionCommand),

    /// Diagnose local Codex installation, config, auth, and runtime health.
    Doctor(DoctorCommand),

    /// Read up to 100 disjoint tasks (1,000 thread IDs total), an account usage report or a weekly window as JSON. The diagnostic control requires one root.
    TaskUsageRead {
        /// Path to a JSON object containing the tasks to read.
        #[arg(value_name = "REQUEST_JSON", value_hint = clap::ValueHint::FilePath, required_unless_present_any = ["weekly_window", "plan_limit_history", "account_probe"])]
        request_json: Option<PathBuf>,
        /// Read the current weekly account quota without querying any threads.
        #[arg(long, conflicts_with = "request_json")]
        weekly_window: bool,
        /// Read the existing seven-day allowance history without querying threads.
        #[arg(long, conflicts_with_all = ["request_json", "weekly_window"])]
        plan_limit_history: bool,
        /// Diagnose one explicitly selected request; the control never measures weekly allowance.
        #[arg(long, value_enum, requires = "request_json", conflicts_with = "weekly_window")]
        diagnostic: Option<task_usage::UsageDiagnostic>,
        #[command(flatten)]
        account: task_usage::AccountProbeArgs,
    },

    /// Run commands directly with full access (legacy sandbox command).
    Sandbox(HostSandboxArgs),

    /// Debugging tools.
    Debug(DebugCommand),

    /// Execpolicy tooling.
    #[clap(hide = true)]
    Execpolicy(ExecpolicyCommand),

    /// Apply the latest diff produced by Codex agent as a `git apply` to your local working tree.
    Apply(ApplyCommand),

    /// Internal: relay stdio to a Unix domain socket.
    #[clap(hide = true, name = "stdio-to-uds")]
    StdioToUds(StdioToUdsCommand),

    /// Inspect feature flags.
    Features(FeaturesCli),
}

#[derive(Debug, Parser)]
#[command(args_conflicts_with_subcommands = true)]
struct HostSandboxArgs {
    #[command(flatten)]
    execution: codex_cli::WindowsCommand,

    #[command(subcommand)]
    action: Option<SandboxAction>,
}

#[derive(Debug, clap::Subcommand)]
enum SandboxAction {
    /// Unsupported compatibility command; KD4 always runs with full access.
    Setup(sandbox_setup::SandboxSetupCommand),
}

#[derive(Debug, Parser)]
struct ExecpolicyCommand {
    #[command(subcommand)]
    sub: ExecpolicySubcommand,
}

#[derive(Debug, clap::Subcommand)]
enum ExecpolicySubcommand {
    /// Check execpolicy files against a command.
    #[clap(name = "check")]
    Check(ExecPolicyCheckCommand),
}

#[derive(Debug, Parser)]
#[command(args_conflicts_with_subcommands = true)]
struct LoginCommand {
    #[clap(skip)]
    config_overrides: CliConfigOverrides,

    #[arg(long = "device-auth")]
    use_device_code: bool,

    /// EXPERIMENTAL: Use custom OAuth issuer base URL (advanced)
    /// Override the OAuth issuer base URL (advanced)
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

#[derive(Debug, Parser)]
struct StdioToUdsCommand {
    /// Path to the Unix domain socket to connect to.
    #[arg(value_name = "SOCKET_PATH", value_parser = parse_socket_path)]
    socket_path: AbsolutePathBuf,
}

fn parse_socket_path(raw: &str) -> Result<AbsolutePathBuf, String> {
    AbsolutePathBuf::relative_to_current_dir(raw)
        .map_err(|err| format!("failed to resolve socket path `{raw}`: {err}"))
}

fn main() -> anyhow::Result<()> {
    // SAFETY: This binary has not started any threads or invoked runtime code.
    let remote_control_disabled = unsafe { codex_app_server::take_remote_control_disabled_env() };
    let prepare_main = move || {
        // SAFETY: dotenv loading has finished and no runtime threads exist yet.
        unsafe { codex_process_hardening::pre_main_hardening() };
        let cli = parse_multitool_cli(std::env::args_os());
        move |arg0_paths: Arg0DispatchPaths| async move {
            cli_main(cli, arg0_paths, remote_control_disabled).await
        }
    };
    // SAFETY: Process startup is single-threaded. The callback only hardens the
    // process and parses the CLI synchronously before PATH aliases are installed.
    exit_on_runtime_retirement_failure(unsafe {
        arg0_dispatch_or_else_with_pre_runtime(prepare_main)
    })
}

async fn cli_main(
    cli: MultitoolCli,
    arg0_paths: Arg0DispatchPaths,
    remote_control_disabled: bool,
) -> anyhow::Result<()> {
    let MultitoolCli {
        config_overrides: root_config_overrides,
        feature_toggles: _,
        root,
        subcommand,
    } = cli;
    let root_strict_config = root.strict_config;
    reject_root_strict_config_for_subcommand(root_strict_config, &subcommand)?;
    if let Some(subcommand) = subcommand.as_ref() {
        profile_v2_for_subcommand(&root, subcommand)?;
        if root.cwd.is_some() {
            match subcommand {
                Subcommand::Login(_)
                | Subcommand::Logout(_)
                | Subcommand::Plugin(_)
                | Subcommand::Completion(_)
                | Subcommand::Debug(DebugCommand {
                    subcommand: DebugSubcommand::Models,
                })
                | Subcommand::Execpolicy(_)
                | Subcommand::StdioToUds(_)
                | Subcommand::Features(_) => anyhow::bail!(
                    "root `--cd` is not supported for this command; launch from the intended directory"
                ),
                // App server, sandbox, and doctor validate their own modes below.
                Subcommand::Exec(_)
                | Subcommand::Mcp(_)
                | Subcommand::AppServer(_)
                | Subcommand::App(_)
                | Subcommand::Doctor(_)
                | Subcommand::TaskUsageRead { .. }
                | Subcommand::Sandbox(_)
                | Subcommand::Debug(DebugCommand {
                    subcommand: DebugSubcommand::PromptInput(_),
                })
                | Subcommand::Apply(_) => {}
            }
        }
    }

    match subcommand {
        None => anyhow::bail!("a command is required; run `codex --help` to list commands"),
        Some(Subcommand::Exec(mut exec_cli)) => {
            inherit_exec_root_options(&mut exec_cli, &root)?;
            exec_cli.strict_config |= root_strict_config;
            prepend_config_flags(
                &mut exec_cli.config_overrides,
                root_config_overrides.clone(),
            );
            codex_exec::run_main(exec_cli, arg0_paths.clone()).await?;
        }
        Some(Subcommand::Mcp(mut mcp_cli)) => {
            // Propagate any root-level config overrides (e.g. `-c key=value`).
            prepend_config_flags(&mut mcp_cli.config_overrides, root_config_overrides.clone());
            let loader_overrides =
                loader_overrides_for_profile(root.config_profile_v2.as_ref()).await?;
            mcp_cli.run(loader_overrides, root.shared.cwd).await?;
        }
        Some(Subcommand::Plugin(plugin_cli)) => {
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
        Some(Subcommand::AppServer(app_server_cli)) => {
            app_server_cmd::run(
                app_server_cli,
                &root,
                root_config_overrides,
                &arg0_paths,
                remote_control_disabled,
            )
            .await?;
        }
        Some(Subcommand::App(mut app_cli)) => {
            if let Some(cwd) = root.shared.cwd {
                app_cli.path = cwd.join(app_cli.path);
            }
            app_cmd::run_app(app_cli).await?;
        }
        Some(Subcommand::Login(mut login_cli)) => {
            prepend_config_flags(
                &mut login_cli.config_overrides,
                root_config_overrides.clone(),
            );
            match login_cli.action {
                Some(LoginSubcommand::Status) => {
                    run_login_status(login_cli.config_overrides).await;
                }
                None => {
                    if login_cli.use_device_code {
                        run_login_with_device_code(
                            login_cli.config_overrides,
                            login_cli.issuer_base_url,
                        )
                        .await;
                    } else {
                        run_login_with_chatgpt(login_cli.config_overrides).await;
                    }
                }
            }
        }
        Some(Subcommand::Logout(mut logout_cli)) => {
            prepend_config_flags(
                &mut logout_cli.config_overrides,
                root_config_overrides.clone(),
            );
            run_logout(logout_cli.config_overrides).await;
        }
        Some(Subcommand::Completion(completion_cli)) => {
            print_completion(completion_cli)?;
        }
        Some(Subcommand::Doctor(doctor_cli)) => {
            doctor::run_doctor(
                doctor_cli,
                root_config_overrides.clone(),
                &root,
                &arg0_paths,
            )
            .await?;
        }
        Some(Subcommand::TaskUsageRead {
            request_json,
            diagnostic,
            plan_limit_history,
            account,
            ..
        }) => {
            task_usage::run(
                request_json,
                diagnostic,
                plan_limit_history,
                account,
                root_config_overrides,
                &root,
            )
            .await?;
        }
        Some(Subcommand::Sandbox(sandbox_cli)) => {
            if let Some(SandboxAction::Setup(setup_cli)) = sandbox_cli.action {
                anyhow::ensure!(
                    root.config_profile_v2.is_none() && root.cwd.is_none(),
                    "sandbox setup does not support --profile or --cd"
                );
                sandbox_setup::run(setup_cli).await?;
                return Ok(());
            }
            // The command would otherwise run in the current directory with no
            // sign that the root-level directory was dropped.
            anyhow::ensure!(
                root.cwd.is_none(),
                "`--cd` before `sandbox` is not supported; pass `-C DIR` after `sandbox` or launch from the intended directory"
            );
            let mut sandbox_cli = sandbox_cli.execution;
            let config_profile = sandbox_cli
                .config_profile
                .as_ref()
                .or(root.config_profile_v2.as_ref());
            let loader_overrides = loader_overrides_for_profile(config_profile).await?;
            prepend_config_flags(
                &mut sandbox_cli.config_overrides,
                root_config_overrides.clone(),
            );
            codex_cli::run_command_under_windows_sandbox(sandbox_cli, loader_overrides).await?;
        }
        Some(Subcommand::Debug(DebugCommand { subcommand })) => match subcommand {
            DebugSubcommand::Models => {
                run_debug_models_command(root_config_overrides).await?;
            }
            DebugSubcommand::PromptInput(cmd) => {
                run_debug_prompt_input_command(
                    cmd,
                    root_config_overrides,
                    root,
                    arg0_paths.clone(),
                )
                .await?;
            }
        },
        Some(Subcommand::Execpolicy(ExecpolicyCommand { sub })) => match sub {
            ExecpolicySubcommand::Check(cmd) => cmd.run()?,
        },
        Some(Subcommand::Apply(mut apply_cli)) => {
            prepend_config_flags(
                &mut apply_cli.config_overrides,
                root_config_overrides.clone(),
            );
            run_apply_command(apply_cli, root.shared.cwd.clone()).await?;
        }
        Some(Subcommand::StdioToUds(cmd)) => {
            let socket_path = cmd.socket_path;
            codex_stdio_to_uds::run(socket_path.as_path()).await?;
        }
        Some(Subcommand::Features(FeaturesCli { sub })) => {
            features_cmd::run(sub, root_config_overrides).await?;
        }
    }

    Ok(())
}
