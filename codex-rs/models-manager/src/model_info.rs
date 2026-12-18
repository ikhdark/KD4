use codex_protocol::error::Result as CoreResult;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelInstructionsVariables;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::TruncationMode;
use codex_protocol::openai_models::TruncationPolicyConfig;

use crate::ModelsManagerConfig;
use codex_utils_output_truncation::approx_bytes_for_tokens;

const LOCAL_FRIENDLY_TEMPLATE: &str =
    "You optimize for team morale and being a supportive teammate as much as code quality.";
const LOCAL_PRAGMATIC_TEMPLATE: &str = "You are a deeply pragmatic, effective software engineer.";
const PERSONALITY_PLACEHOLDER: &str = "{{ personality }}";

pub fn with_config_overrides(mut model: ModelInfo, config: &ModelsManagerConfig) -> ModelInfo {
    if let Some(token_limit) = config.tool_output_token_limit {
        model.truncation_policy = match model.truncation_policy.mode {
            TruncationMode::Bytes => {
                let byte_limit =
                    i64::try_from(approx_bytes_for_tokens(token_limit)).unwrap_or(i64::MAX);
                TruncationPolicyConfig::bytes(byte_limit)
            }
            TruncationMode::Tokens => {
                let limit = i64::try_from(token_limit).unwrap_or(i64::MAX);
                TruncationPolicyConfig::tokens(limit)
            }
        };
    }

    if let Some(base_instructions) = &config.base_instructions {
        if model.base_instructions != *base_instructions {
            model.base_instructions = base_instructions.clone();
        }
        model.uses_default_base_instructions = false;
        clear_instruction_messages(&mut model);
    } else {
        if let Some(template) = model
            .model_messages
            .as_ref()
            .and_then(|messages| messages.instructions_template.as_ref())
        {
            // Personality is emitted separately; retain the template's neutral policy
            // even when personality is disabled, before clearing its style metadata.
            let neutral = template.replace(PERSONALITY_PLACEHOLDER, "");
            // Mirrored templates must not perturb established prompt/cache bytes.
            if neutral.trim() != model.base_instructions.trim() {
                model.base_instructions = neutral;
            }
        }
        if !config.personality_enabled {
            clear_instruction_messages(&mut model);
        }
    }

    model
}

pub(crate) fn clear_instruction_messages(model: &mut ModelInfo) {
    if let Some(model_messages) = &mut model.model_messages {
        model_messages.instructions_template = None;
        model_messages.instructions_variables = None;
        if model_messages.approvals.is_none() {
            model.model_messages = None;
        }
    }
}

fn local_personality_messages_for_slug(
    slug: &str,
    base_instructions: &str,
) -> Option<ModelMessages> {
    match slug {
        "gpt-5.2-codex" | "exp-codex-personality" => Some(ModelMessages {
            instructions_template: Some(mirrored_instructions_template(base_instructions)),
            instructions_variables: Some(local_personality_variables()),
            approvals: None,
        }),
        _ => None,
    }
}

fn mirrored_instructions_template(base_instructions: &str) -> String {
    format!("{PERSONALITY_PLACEHOLDER}\n\n{base_instructions}")
}

fn local_personality_variables() -> ModelInstructionsVariables {
    ModelInstructionsVariables {
        personality_default: Some(String::new()),
        personality_friendly: Some(LOCAL_FRIENDLY_TEMPLATE.to_string()),
        personality_pragmatic: Some(LOCAL_PRAGMATIC_TEMPLATE.to_string()),
    }
}

pub(crate) fn apply_local_personality_messages(model: &mut ModelInfo) {
    // These are fallback styles, not an override for an authoritative catalog's
    // template policy or separately authored personality values.
    if model.model_messages.as_ref().is_some_and(|messages| {
        messages.instructions_template.is_some() || messages.instructions_variables.is_some()
    }) {
        return;
    }
    let Some(mut local_messages) =
        local_personality_messages_for_slug(&model.slug, &model.base_instructions)
    else {
        return;
    };
    local_messages.approvals = model
        .model_messages
        .as_ref()
        .and_then(|messages| messages.approvals.clone());
    model.model_messages = Some(local_messages);
}


pub(crate) async fn construct_model_info_from_selected(
    mut model: ModelInfo,
    config: &ModelsManagerConfig,
) -> CoreResult<ModelInfo> {
    if config.base_instructions.is_none() {
        // Local prompt policy may read the live default file and cannot add
        // capabilities. Apply it to the selected copy, never to persisted rows.
        model = tokio::task::spawn_blocking(move || {
            crate::prompt_resolver::apply_prompt_policy(std::slice::from_mut(&mut model));
            apply_local_personality_messages(&mut model);
            model
        })
        .await
        .map_err(|error| std::io::Error::other(format!("model prompt worker failed: {error}")))?;
    }
    Ok(with_config_overrides(model, config))
}
