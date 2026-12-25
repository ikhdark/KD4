//! Owns the configuration a child agent inherits from its parent's turn.

use crate::FunctionCallError;
use crate::config::Config;
use crate::session::turn_context::TurnContext;

/// Builds the base config snapshot for a newly spawned sub-agent.
///
/// The returned config starts from the parent's effective config and then refreshes the
/// runtime-owned fields carried on `turn`, including the active base prompt, model selection,
/// reasoning settings, approval policy, sandbox, and cwd. Cloning stale config state directly
/// can send the child agent out with the wrong provider or runtime policy.
pub(crate) fn build_agent_spawn_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_shared_config(turn)?;
    config.base_instructions = (!turn.model_info.uses_default_base_instructions)
        .then(|| turn.base_instructions.text.clone());
    // Read-only work defaults to Standard. Otherwise leave the tier unset to
    // follow the live root tier unless an explicit tier was requested.
    config.service_tier = None;
    Ok(config)
}

/// New work uses the admitting step's cwd before worker preflight.
/// Resume intentionally continues to use its separate stored-child configuration path.
pub(crate) fn build_agent_spawn_config_for_step(
    step: &crate::session::step_context::StepContext,
) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_spawn_config(&step.turn)?;
    if let Some(cwd) = step
        .environments
        .primary()
        .and_then(|primary| primary.cwd().to_abs_path().ok())
    {
        config.cwd = cwd;
    }
    Ok(config)
}

pub(crate) fn build_agent_resume_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let mut config = build_agent_shared_config(turn)?;
    // For resume, keep base instructions sourced from rollout/session metadata.
    config.base_instructions = None;
    Ok(config)
}

fn build_agent_shared_config(turn: &TurnContext) -> Result<Config, FunctionCallError> {
    let base_config = turn.config.clone();
    let mut config = (*base_config).clone();
    config.model = Some(turn.model_info.slug.clone());
    config.model_reasoning_effort = turn
        .current_reasoning_effort()
        .or_else(|| turn.model_info.default_reasoning_level.clone());
    config.model_reasoning_summary = Some(turn.reasoning_summary);
    config.developer_instructions = turn.developer_instructions.clone();
    apply_spawn_agent_runtime_overrides(&mut config, turn)?;

    Ok(config)
}

/// Copies runtime-only turn state onto a child config before it is handed to `AgentControl`.
///
/// These values are chosen by the live turn rather than persisted config, so leaving them stale
/// can make a child agent disagree with its parent about approval policy, cwd, or sandboxing.
pub(crate) fn apply_spawn_agent_runtime_overrides(
    config: &mut Config,
    turn: &TurnContext,
) -> Result<(), FunctionCallError> {
    // Per-turn config already contains the live profile, id and roots together.
    config.permissions = turn.config.permissions.clone();
    config
        .permissions
        .approval_policy
        .set(turn.approval_policy.value())
        .map_err(|err| {
            FunctionCallError::RespondToModel(format!("approval_policy is invalid: {err}"))
        })?;
    let turn_cwd = turn.cwd().clone();
    config.cwd = turn_cwd;
    config.validation_mode = turn.validation_mode;
    Ok(())
}
