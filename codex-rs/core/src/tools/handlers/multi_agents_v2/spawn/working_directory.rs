//! Owns which directory a spawned worker may start in.

use codex_utils_absolute_path::AbsolutePathBuf;

use super::arguments::SpawnAgentArgs;
use super::super::*;

pub(super) async fn admit_working_directory(
    args: &SpawnAgentArgs,
    config: &mut codex_runtime_config::Config,
    primary: &crate::session::turn_context::TurnEnvironment,
) -> Result<AbsolutePathBuf, FunctionCallError> {
    let admission_cwd = primary.native_cwd().clone();
    let admission_cwd = if let Some(cwd) = args.cwd.as_deref() {
        let selected = tokio::fs::canonicalize(cwd).await.map_err(|error| {
            pre_effect_refusal("spawn_agent_cwd", format!("agent_control/spawn: cannot resolve cwd {cwd}: {error}"))
        })?;
        if !tokio::fs::metadata(&selected).await.is_ok_and(|metadata| metadata.is_dir()) {
            return Err(pre_effect_refusal("spawn_agent_cwd", "agent_control/spawn: cwd must be an existing local directory",
            ));
        }
        if !config.permissions.file_system_sandbox_policy()
            .can_read_path_with_cwd(&selected, admission_cwd.as_path())
        {
            return Err(pre_effect_refusal("spawn_agent_cwd", "agent_control/spawn: selected cwd is outside inherited read permissions",
            ));
        }
        // Changing a task's location is not a permission grant. Pin any implicit
        // project root to the parent's directory before changing the child cwd.
        if config.permissions.workspace_roots().is_empty() {
            config.permissions.set_workspace_roots(vec![admission_cwd.clone()]);
        }
        if config.workspace_roots.is_empty() {
            config.workspace_roots = config.permissions.workspace_roots().to_vec();
        }
        AbsolutePathBuf::from_absolute_path(selected)
            .map_err(|error| FunctionCallError::RespondToModel(error.to_string()))?
    } else {
        admission_cwd
    };
    Ok(admission_cwd)
}
