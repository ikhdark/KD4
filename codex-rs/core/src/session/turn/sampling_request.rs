//! Owns assembling one logical model request from the turn's history.

use crate::context_manager::ContextManager;
use crate::context_manager::PreparedPromptInput;
use crate::session::turn_context::TurnContext;

pub(crate) fn prepare_sampling_prompt_for_client(
    history: ContextManager,
    turn_context: &TurnContext,
) -> PreparedPromptInput {
    history.prepare_for_sampling_prompt(&turn_context.model_info.input_modalities)
}
