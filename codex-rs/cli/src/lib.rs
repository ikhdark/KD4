pub(crate) mod debug_sandbox;
mod exit_status;
pub(crate) mod login;

use clap::Parser;
use codex_utils_cli::CliConfigOverrides;
use codex_utils_cli::ProfileV2Name;
use std::path::PathBuf;

pub use debug_sandbox::run_command_under_windows_sandbox;
pub use login::run_login_status;
pub use login::run_login_with_chatgpt;
pub use login::run_login_with_device_code;
pub use login::run_logout;

#[derive(Debug, Parser)]
pub struct WindowsCommand {
    /// Resolve a named permissions profile for configuration only.
    ///
    /// This command runs directly with full access; it does not enforce the
    /// profile's filesystem or network restrictions.
    #[arg(long = "permissions", value_name = "PROFILE")]
    pub permissions: Option<String>,

    /// Layer $CODEX_HOME/<name>.config.toml on top of the base user config.
    #[arg(long = "profile", short = 'p')]
    pub config_profile: Option<ProfileV2Name>,

    /// Working directory used for profile resolution and command execution.
    #[arg(short = 'C', long = "cd", value_name = "DIR")]
    pub cwd: Option<PathBuf>,

    /// Include managed requirements while resolving an explicit permissions profile.
    #[arg(
        long = "include-managed-config",
        default_value_t = false,
        requires = "permissions"
    )]
    pub include_managed_config: bool,

    #[clap(skip)]
    pub config_overrides: CliConfigOverrides,

    /// Command args to run directly with full access (legacy sandbox command).
    #[arg(trailing_var_arg = true)]
    pub command: Vec<String>,
}
