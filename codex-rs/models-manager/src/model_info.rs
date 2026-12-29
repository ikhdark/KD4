//! Owns the model metadata of a turn: the selected catalog row with the configuration applied.

use codex_protocol::models::default_base_instructions_shared;
use codex_protocol::openai_models::ModelInfo;

use crate::ModelsManagerConfig;

pub(crate) fn construct_model_info_from_selected(
    mut model: ModelInfo,
    config: &ModelsManagerConfig,
) -> ModelInfo {
    // Every model runs on the configured instructions or KD4's own, never on
    // the prompt its catalog row carries.
    model.uses_default_base_instructions = config.base_instructions.is_none();
    model.base_instructions = match &config.base_instructions {
        Some(configured) => configured.clone(),
        None => default_base_instructions_shared().to_string(),
    };
    model
}
