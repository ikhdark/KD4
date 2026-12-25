//! Owns resolving where a decoded exec_command request will run.

use std::path::Path;

use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use tokio_util::sync::CancellationToken;

use crate::FunctionCallError;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnEnvironment;
use crate::tools::handlers::before_launch;
use crate::tools::handlers::command_argument_refusal;
use crate::tools::handlers::command_not_started;
use crate::tools::handlers::parse_arguments;
use crate::tools::handlers::parse_arguments_with_base_path;
use crate::tools::handlers::unified_exec::arguments::ExecCommandArgs;
use crate::tools::handlers::unified_exec::arguments::ExecCommandEnvironmentArgs;

/// Where one command runs, and whether its files may be analyzed natively.
pub(super) struct LaunchSite {
    pub(super) turn_environment: TurnEnvironment,
    pub(super) cwd: PathUri,
    pub(super) native_cwd: AbsolutePathBuf,
    pub(super) allow_native_analysis: bool,
}

impl LaunchSite {
    pub(super) fn policy_cwd(&self) -> Option<&Path> {
        self.allow_native_analysis.then_some(self.native_cwd.as_path())
    }
}

pub(super) async fn resolve_request(
    arguments: &str,
    nested: bool,
    allow_native_analysis: bool,
    step_context: &StepContext,
    cancellation_token: &CancellationToken,
) -> Result<(LaunchSite, ExecCommandArgs), FunctionCallError> {
    let environment_args: ExecCommandEnvironmentArgs = parse_arguments(arguments)?;
    if !nested && environment_args.output_encoding.is_some() {
        return Err(command_argument_refusal(
            "output_encoding is supported only for exec_command inside Code Mode".to_string(),
        ));
    }
    let turn_environment = crate::tools::handlers::wait_for_observed_tool_environment(
        &step_context.environments,
        cancellation_token,
    )
    .await
    .map_err(before_launch(command_not_started))?;
    let Some(turn_environment) = turn_environment else {
        return Err(command_not_started(
            "exec_command requires a ready local execution environment".to_string(),
        ));
    };
    let cwd = environment_args
        .resolve_cwd(turn_environment.cwd())
        .map_err(|err| command_argument_refusal(err.to_string()))?;

    // Only native workdirs can seed the permission parser and native launch.
    let native_cwd = cwd.to_abs_path()
        .map_err(|error| command_argument_refusal(error.to_string()))?;
    if cwd.infer_path_convention() != Some(PathConvention::native()) {
        return Err(command_argument_refusal(format!(
            "path URI `{cwd}` does not use the host's native {} path convention",
            PathConvention::native()
        )));
    }
    let args: ExecCommandArgs = parse_arguments_with_base_path(arguments, &native_cwd)?;
    #[cfg(windows)]
    {
        use codex_protocol::shell_environment::WindowsEnvironmentKey;

        let mut names = std::collections::BTreeSet::new();
        if args.env.keys().any(|name| !names.insert(WindowsEnvironmentKey::new(name.as_ref()))) {
            return Err(command_argument_refusal(
                "Command environment contains case-insensitive duplicate names.".into(),
            ));
        }
    }
    Ok((LaunchSite { turn_environment, cwd, native_cwd, allow_native_analysis }, args))
}
