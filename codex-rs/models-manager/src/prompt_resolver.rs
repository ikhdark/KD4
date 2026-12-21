use crate::model_info::clear_instruction_messages;
use codex_protocol::models::default_base_instructions;
use codex_protocol::openai_models::ModelInfo;
use tracing::debug;

/// Authoritative registration for models that use the fork's local prompt policy.
pub(crate) const LOCAL_PROMPT_POLICY_SLUGS: &[&str] = &[
    "gpt-6.3-astra",
    "gpt-6.2-sol",
    "gpt-6.2-astra",
    "gpt-6-astra",
    "gpt-6.1-sol",
    "gpt-6.1-terra",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-5.5",
    "gpt-5.4",
    "gpt-5.4-mini",
    "gpt-5.2",
    "gpt-daybreak-blue-latest",
    "gpt-daybreak-red-latest",
    "codex-auto-review",
];

/// Resolve the selected catalog copy when no explicit base was configured.
/// Even an empty catalog prompt is authored text, not a missing model fallback.
pub(crate) fn apply_prompt_policy(model: &mut ModelInfo) {
    let (prompt_id, prompt_source, prompt_normalization) =
        if LOCAL_PROMPT_POLICY_SLUGS.contains(&model.slug.as_str()) {
            // Setup may reuse the last published default while a refresh is busy.
            model.base_instructions = default_base_instructions();
            model.uses_default_base_instructions = true;
            clear_instruction_messages(model);
            ("LocalPolicy", "LocalModelPolicy", "Trim")
        } else {
            ("Catalog", "Catalog", "Preserve")
        };
    debug!(
        model_slug = %model.slug,
        %prompt_id,
        %prompt_source,
        %prompt_normalization,
        "resolved model base instructions"
    );
}

