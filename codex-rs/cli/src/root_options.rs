//! Owns which options given before a subcommand apply to it.

use std::path::PathBuf;

use clap::Parser;
use codex_config::LoaderOverrides;
use codex_core::config::find_codex_home_async;
use codex_core::config::resolve_profile_v2_config_path;
use codex_exec::Cli as ExecCli;
use codex_utils_cli::ApprovalModeCliArg;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::ProfileV2Name;
use codex_utils_cli::SharedCliOptions;

use crate::app_server_cmd::app_server_subcommand_name;
use crate::debug_cmd::DebugCommand;
use crate::debug_cmd::DebugSubcommand;
use crate::features_cmd::FeaturesCli;
use crate::features_cmd::FeaturesSubcommand;
use super::ExecpolicyCommand;
use super::ExecpolicySubcommand;
use super::Subcommand;

/// Runtime options accepted before a subcommand. Each subcommand's routing
/// policy decides which of them it inherits.
#[derive(Debug, Parser, Clone, Default)]
pub(super) struct RootOptions {
    /// Error out when config.toml contains fields that are not recognized by this version of Codex.
    #[arg(long = "strict-config", default_value_t = false)]
    pub(crate) strict_config: bool,

    #[clap(flatten)]
    pub(crate) shared: SharedCliOptions,

    /// Attach a literal image path without comma splitting (exec and debug prompt-input).
    #[arg(long = "image-path", value_name = "FILE", num_args = 1)]
    pub(crate) image_paths: Vec<PathBuf>,

    /// Render this approval policy in `debug prompt-input`; not an approval switch for exec.
    #[arg(long = "ask-for-approval", short = 'a')]
    pub(crate) approval_policy: Option<ApprovalModeCliArg>,
}

impl std::ops::Deref for RootOptions {
    type Target = SharedCliOptions;

    fn deref(&self) -> &Self::Target {
        &self.shared
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SubcommandRoutingPolicy {
    strict_config_name: &'static str,
    supports_profile: bool,
    supports_strict_config: bool,
}

impl SubcommandRoutingPolicy {
    pub(super) const fn new(
        command_name: &'static str,
        supports_profile: bool,
        supports_strict_config: bool,
    ) -> Self {
        Self {
            strict_config_name: command_name,
            supports_profile,
            supports_strict_config,
        }
    }

    const fn with_strict_config_name(mut self, strict_config_name: &'static str) -> Self {
        self.strict_config_name = strict_config_name;
        self
    }
}

impl Subcommand {
    /// Authoritative policy for root-option routing into a selected command.
    fn routing_policy(&self) -> SubcommandRoutingPolicy {
        match self {
            Self::Exec(_) => SubcommandRoutingPolicy::new("exec", true, true),
            Self::Login(_) => SubcommandRoutingPolicy::new("login", false, false),
            Self::Logout(_) => SubcommandRoutingPolicy::new("logout", false, false),
            Self::Mcp(_) => SubcommandRoutingPolicy::new("mcp", true, false),
            Self::Plugin(_) => SubcommandRoutingPolicy::new("plugin", false, false),
            Self::AppServer(app_server) => {
                let name = app_server_subcommand_name(app_server.subcommand.as_ref());
                SubcommandRoutingPolicy::new(name, false, app_server.subcommand.is_none())
            }
            Self::App(_) => SubcommandRoutingPolicy::new("app", false, false),
            Self::Completion(_) => SubcommandRoutingPolicy::new("completion", false, false),
            Self::Doctor(_) => SubcommandRoutingPolicy::new("doctor", false, true),
            Self::TaskUsageRead { .. } => {
                SubcommandRoutingPolicy::new("task-usage-read", true, true)
            }
            Self::Sandbox(_) => SubcommandRoutingPolicy::new("sandbox", true, false),
            Self::Debug(DebugCommand { subcommand }) => {
                let (name, supports_profile) = match subcommand {
                    DebugSubcommand::Models => ("debug models", false),
                    DebugSubcommand::PromptInput(_) => ("debug prompt-input", true),
                    DebugSubcommand::RunTurn(_) => ("debug run-turn", false),
                };
                SubcommandRoutingPolicy::new(name, supports_profile, false)
                    .with_strict_config_name("debug")
            }
            Self::Execpolicy(ExecpolicyCommand { sub }) => {
                let name = match sub {
                    ExecpolicySubcommand::Check(_) => "execpolicy check",
                };
                SubcommandRoutingPolicy::new(name, false, false)
                    .with_strict_config_name("execpolicy")
            }
            Self::Apply(_) => SubcommandRoutingPolicy::new("apply", false, false),
            Self::StdioToUds(_) => SubcommandRoutingPolicy::new("stdio-to-uds", false, false),
            Self::Features(FeaturesCli { sub }) => {
                let name = match sub {
                    FeaturesSubcommand::List => "features list",
                    FeaturesSubcommand::Enable(_) => "features enable",
                    FeaturesSubcommand::Disable(_) => "features disable",
                };
                SubcommandRoutingPolicy::new(name, false, false).with_strict_config_name("features")
            }
        }
    }
}

pub(super) fn profile_v2_for_subcommand<'a>(
    root: &'a RootOptions,
    subcommand: &Subcommand,
) -> anyhow::Result<Option<&'a ProfileV2Name>> {
    let Some(profile_v2) = root.config_profile_v2.as_ref() else {
        return Ok(None);
    };

    if subcommand.routing_policy().supports_profile {
        Ok(Some(profile_v2))
    } else {
        anyhow::bail!(
            "--profile only applies to `codex exec`, `codex mcp`, `codex sandbox`, `codex debug prompt-input`, and `codex task-usage-read`."
        )
    }
}

pub(super) async fn loader_overrides_for_profile(
    profile_v2: Option<&ProfileV2Name>,
) -> anyhow::Result<LoaderOverrides> {
    match profile_v2 {
        Some(profile_v2) => {
            let codex_home = find_codex_home_async().await?;
            Ok(LoaderOverrides {
                user_config_path: Some(resolve_profile_v2_config_path(&codex_home, profile_v2)),
                user_config_profile: Some(profile_v2.clone()),
                ..Default::default()
            })
        }
        None => Ok(LoaderOverrides::default()),
    }
}

pub(super) fn inherit_exec_root_options(exec: &mut ExecCli, root: &RootOptions) -> anyhow::Result<()> {
    anyhow::ensure!(
        root.approval_policy.is_none(),
        "--ask-for-approval is not supported with exec; headless execution never prompts"
    );
    exec.shared.inherit_exec_root_options(&root.shared);
    Ok(())
}

/// Prepend root-level overrides so they have lower precedence than
/// CLI-specific ones specified after the subcommand (if any).
pub(super) fn prepend_config_flags(
    subcommand_config_overrides: &mut CliConfigOverrides,
    cli_config_overrides: CliConfigOverrides,
) {
    subcommand_config_overrides.prepend_root_overrides(cli_config_overrides);
}

pub(super) fn reject_root_strict_config_for_subcommand(
    strict_config: bool,
    subcommand: &Subcommand,
) -> anyhow::Result<()> {
    if !strict_config {
        return Ok(());
    }

    match unsupported_subcommand_name_for_strict_config(subcommand) {
        Some(subcommand_name) => {
            reject_strict_config_for_unsupported_subcommand(strict_config, subcommand_name)
        }
        None => Ok(()),
    }
}

/// Return the selected subcommand name when a root-level `--strict-config`
/// flag should be rejected after parsing.
///
/// `--strict-config` is parsed on the root CLI so wrappers can forward it into
/// the selected command. Clap accepts that root flag before the dispatcher
/// knows which subcommand the user selected, so unsupported subcommands need an
/// explicit post-parse reject path.
///
/// `Some(...)` returns the user-facing command name fragment to embed in the
/// rejection error, such as `mcp` or `app-server proxy`. `None` means the
/// selected command is allowed to inherit root `--strict-config`.
fn unsupported_subcommand_name_for_strict_config(
    subcommand: &Subcommand,
) -> Option<&'static str> {
    let policy = subcommand.routing_policy();
    (!policy.supports_strict_config).then_some(policy.strict_config_name)
}

pub(super) fn reject_strict_config_for_unsupported_subcommand(
    strict_config: bool,
    subcommand: &str,
) -> anyhow::Result<()> {
    if strict_config {
        anyhow::bail!("`--strict-config` is not supported for `codex {subcommand}`");
    }
    Ok(())
}
