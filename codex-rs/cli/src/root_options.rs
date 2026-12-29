//! Owns which options given before a subcommand apply to it.

use std::path::PathBuf;

use clap::Parser;
use codex_config::LoaderOverrides;
use codex_utils_cli::ApprovalModeCliArg;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::ProfileV2Name;
use codex_utils_cli::SharedCliOptions;

use crate::Subcommand;
use crate::app_server_cmd::AppServerCommand;
use crate::app_server_cmd::AppServerSubcommand;
use crate::debug_cmd::DebugCommand;
use crate::debug_cmd::DebugSubcommand;
use crate::features_cmd::FeaturesCli;
use crate::features_cmd::FeaturesSubcommand;

/// Runtime options accepted before a subcommand. `Subcommand::root_options`
/// decides which of them it reads.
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

    /// Approval policy for `doctor` and `debug prompt-input`; not an approval switch for exec.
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
enum RootOption {
    StrictConfig,
    Image,
    Model,
    Profile,
    Permissions,
    BypassHookTrust,
    Cd,
    AddDir,
    AskForApproval,
}

impl RootOption {
    fn flag(self) -> &'static str {
        match self {
            Self::StrictConfig => "--strict-config",
            Self::Image => "--image",
            Self::Model => "--model",
            Self::Profile => "--profile",
            Self::Permissions => "--permissions",
            Self::BypassHookTrust => "--dangerously-bypass-hook-trust",
            Self::Cd => "--cd",
            Self::AddDir => "--add-dir",
            Self::AskForApproval => "--ask-for-approval",
        }
    }
}

impl RootOptions {
    /// The options present on the command line.
    fn given(&self) -> Vec<RootOption> {
        let Self {
            strict_config,
            shared:
                SharedCliOptions {
                    images,
                    model,
                    config_profile_v2,
                    permissions,
                    bypass_hook_trust,
                    cwd,
                    add_dir,
                },
            image_paths,
            approval_policy,
        } = self;
        [
            (*strict_config, RootOption::StrictConfig),
            (!images.is_empty() || !image_paths.is_empty(), RootOption::Image),
            (model.is_some(), RootOption::Model),
            (config_profile_v2.is_some(), RootOption::Profile),
            (permissions.is_some(), RootOption::Permissions),
            (*bypass_hook_trust, RootOption::BypassHookTrust),
            (cwd.is_some(), RootOption::Cd),
            (!add_dir.is_empty(), RootOption::AddDir),
            (approval_policy.is_some(), RootOption::AskForApproval),
        ]
        .into_iter()
        .filter_map(|(given, option)| given.then_some(option))
        .collect()
    }
}

impl Subcommand {
    /// The name of the selected command and the root options that it reads.
    fn root_options(&self) -> (&'static str, &'static [RootOption]) {
        use RootOption::*;
        match self {
            Self::Exec(_) => (
                "exec",
                &[
                    StrictConfig, Image, Model, Profile, Permissions, BypassHookTrust, Cd, AddDir,
                ],
            ),
            Self::Login(_) => ("login", &[]),
            Self::Logout(_) => ("logout", &[]),
            Self::Mcp(_) => ("mcp", &[Profile, Cd]),
            Self::Plugin(_) => ("plugin", &[]),
            Self::AppServer(AppServerCommand { subcommand, .. }) => match subcommand {
                None => ("app-server", &[StrictConfig]),
                Some(AppServerSubcommand::Proxy(_)) => ("app-server proxy", &[]),
            },
            Self::Completion(_) => ("completion", &[]),
            Self::Doctor(doctor) if doctor.runtime_only => ("doctor --runtime-only", &[]),
            Self::Doctor(_) => (
                "doctor",
                &[StrictConfig, Model, Permissions, Cd, AddDir, AskForApproval],
            ),
            Self::Debug(DebugCommand { subcommand }) => match subcommand {
                DebugSubcommand::Models => ("debug models", &[]),
                DebugSubcommand::PromptInput(_) => (
                    "debug prompt-input",
                    &[
                        Image, Model, Profile, Permissions, BypassHookTrust, Cd, AddDir,
                        AskForApproval,
                    ],
                ),
                DebugSubcommand::RunTurn(_) => ("debug run-turn", &[]),
            },
            Self::Features(FeaturesCli { sub }) => match sub {
                FeaturesSubcommand::List => ("features list", &[]),
                FeaturesSubcommand::Enable(_) => ("features enable", &[]),
                FeaturesSubcommand::Disable(_) => ("features disable", &[]),
            },
        }
    }
}

/// Refuses a root option that the selected command would drop without a word.
pub(super) fn reject_unread_root_options(
    root: &RootOptions,
    subcommand: &Subcommand,
) -> Result<(), String> {
    let (name, read) = subcommand.root_options();
    let Some(option) = root.given().into_iter().find(|option| !read.contains(option)) else {
        return Ok(());
    };
    let hint = match (option, subcommand) {
        (RootOption::AskForApproval, Subcommand::Exec(_)) => {
            "; headless execution never prompts"
        }
        (RootOption::Model, Subcommand::AppServer(AppServerCommand { subcommand: None, .. })) => {
            "; use `-c model=...` to set the server-wide default"
        }
        (RootOption::Cd, _) => "; launch it from the intended directory",
        _ => "",
    };
    Err(format!("`{}` is not supported for `codex {name}`{hint}", option.flag()))
}

pub(super) fn loader_overrides_for_profile(
    profile_v2: Option<ProfileV2Name>,
) -> LoaderOverrides {
    LoaderOverrides {
        user_config_profile: profile_v2,
        ..Default::default()
    }
}

/// Prepend root-level overrides so they have lower precedence than
/// CLI-specific ones specified after the subcommand (if any).
pub(super) fn prepend_config_flags(
    subcommand_config_overrides: &mut CliConfigOverrides,
    cli_config_overrides: CliConfigOverrides,
) {
    subcommand_config_overrides.prepend_root_overrides(cli_config_overrides);
}
