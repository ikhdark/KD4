use codex_protocol::config_types::ReasoningSummary;
use codex_protocol::openai_models::ConfigShellToolType;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::openai_models::ModelInstructionsVariables;
use codex_protocol::openai_models::ModelMessages;
use codex_protocol::openai_models::ModelVisibility;
use codex_protocol::openai_models::TruncationMode;
use codex_protocol::openai_models::TruncationPolicyConfig;
use codex_protocol::openai_models::WebSearchToolType;
use codex_protocol::openai_models::default_input_modalities;

use crate::ModelsManagerConfig;
use codex_utils_output_truncation::approx_bytes_for_tokens;
use tracing::warn;

pub const BASE_INSTRUCTIONS: &str = codex_protocol::models::BASE_INSTRUCTIONS_DEFAULT;
const LOCAL_FRIENDLY_TEMPLATE: &str =
    "You optimize for team morale and being a supportive teammate as much as code quality.";
const LOCAL_PRAGMATIC_TEMPLATE: &str = "You are a deeply pragmatic, effective software engineer.";
const PERSONALITY_PLACEHOLDER: &str = "{{ personality }}";

pub fn with_config_overrides(mut model: ModelInfo, config: &ModelsManagerConfig) -> ModelInfo {
    // Runtime config already rejects nonpositive limits. Direct callers can
    // construct ModelsManagerConfig, so do not replace valid catalog limits
    // (or unknown fallback limits) with invalid overrides.
    if let Some(context_window) = config.model_context_window {
        if context_window > 0 {
            model.context_window = Some(
                model
                    .max_context_window
                    .map_or(context_window, |max_context_window| {
                        context_window.min(max_context_window)
                    }),
            );
        } else {
            warn!(context_window, "ignoring nonpositive context window override");
        }
    }
    if let Some(auto_compact_token_limit) = config.model_auto_compact_token_limit {
        if auto_compact_token_limit > 0 {
            model.auto_compact_token_limit = Some(auto_compact_token_limit);
        } else {
            warn!(
                auto_compact_token_limit,
                "ignoring nonpositive auto-compaction token limit override"
            );
        }
    }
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

pub(crate) fn matches_model_slug(model: &str, slug: &str) -> bool {
    model == slug
        || (!slug.is_empty()
            && model
                .strip_prefix(slug)
                .is_some_and(|suffix| suffix.starts_with('-')))
}

/// Strip only one namespace with a simple provider id, not arbitrary alias paths.
pub(crate) fn namespaced_model_suffix(model: &str) -> Option<&str> {
    let (namespace, suffix) = model.split_once('/')?;
    if suffix.contains('/')
        || namespace.is_empty()
        || !namespace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    {
        return None;
    }
    Some(suffix)
}

/// Build a minimal fallback model descriptor for missing/unknown slugs.
pub fn model_info_from_slug(slug: &str) -> ModelInfo {
    fallback_model_info(slug, None)
}

/// Build fallback metadata with an explicit prompt, without resolving the live default.
pub(crate) fn model_info_from_slug_with_base_instructions(
    slug: &str,
    base_instructions: String,
) -> ModelInfo {
    fallback_model_info(slug, Some(base_instructions))
}

fn fallback_model_info(slug: &str, explicit_base_instructions: Option<String>) -> ModelInfo {
    warn!("Unknown model {slug} is used. This will use fallback model metadata.");
    let uses_default_base_instructions = explicit_base_instructions.is_none();
    let base_instructions = explicit_base_instructions
        .unwrap_or_else(|| crate::prompt_resolver::resolve_fallback_prompt(slug));
    let model_messages = if uses_default_base_instructions {
        local_personality_messages_for_slug(slug, &base_instructions)
    } else {
        None
    };
    ModelInfo {
        slug: slug.to_string(),
        display_name: slug.to_string(),
        description: None,
        default_reasoning_level: None,
        supported_reasoning_levels: Vec::new(),
        shell_type: ConfigShellToolType::Default,
        visibility: ModelVisibility::None,
        supported_in_api: true,
        priority: 99,
        additional_speed_tiers: Vec::new(),
        service_tiers: Vec::new(),
        default_service_tier: None,
        availability_nux: None,
        upgrade: None,
        base_instructions,
        uses_default_base_instructions,
        model_messages,
        // Unknown models cannot be assumed to know how to load the skills catalog.
        include_skills_usage_instructions: true,
        include_apps_usage_instructions: true,
        include_plugin_usage_instructions: true,
        supports_reasoning_summaries: false,
        supports_reasoning_effort_updates: false,
        default_reasoning_summary: ReasoningSummary::Auto,
        support_verbosity: false,
        default_verbosity: None,
        apply_patch_tool_type: None,
        web_search_tool_type: WebSearchToolType::Text,
        truncation_policy: TruncationPolicyConfig::bytes(/*limit*/ 10_000),
        supports_parallel_tool_calls: false,
        supports_image_detail_original: false,
        // Prompt/tool defaults are useful without inventing a model capacity.
        // Explicit configuration is applied by `with_config_overrides`.
        context_window: None,
        max_context_window: None,
        auto_compact_token_limit: None,
        comp_hash: None,
        effective_context_window_percent: 95,
        experimental_supported_tools: Vec::new(),
        input_modalities: default_input_modalities(),
        used_fallback_model_metadata: true, // this is the fallback model metadata
        supports_search_tool: false,
        use_responses_lite: false,
        tool_mode: None,
        multi_agent_version: None,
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

/// Refresh a live-default prompt and any local mirror of its prior value together.
pub(crate) fn refresh_default_base_instructions(model: &mut ModelInfo) {
    let base_instructions = codex_protocol::models::default_base_instructions();
    if model.base_instructions == base_instructions {
        return;
    }
    if let Some(messages) = model.model_messages.as_mut()
        && let Some(template) = messages.instructions_template.as_mut()
        && template
            .strip_prefix(PERSONALITY_PLACEHOLDER)
            .and_then(|body| body.strip_prefix("\n\n"))
            == Some(model.base_instructions.as_str())
        && messages.instructions_variables.as_ref().is_some_and(|vars| {
            vars.personality_default.as_deref() == Some("")
                && vars.personality_friendly.as_deref() == Some(LOCAL_FRIENDLY_TEMPLATE)
                && vars.personality_pragmatic.as_deref() == Some(LOCAL_PRAGMATIC_TEMPLATE)
        })
    {
        // Match the local mirror's full shape, not just a template whose
        // neutral body is similar; authored instructions may differ in policy.
        *template = mirrored_instructions_template(&base_instructions);
    }
    model.base_instructions = base_instructions;
}

pub(crate) fn apply_local_personality_messages(model: &mut ModelInfo, requested_slug: &str) {
    // These are fallback styles, not an override for an authoritative catalog's
    // template policy or separately authored personality values.
    if model.model_messages.as_ref().is_some_and(|messages| {
        messages.instructions_template.is_some() || messages.instructions_variables.is_some()
    }) {
        return;
    }
    let Some(mut local_messages) =
        local_personality_messages_for_slug(&model.slug, &model.base_instructions).or_else(|| {
            // Preserve existing exact registrations when the active catalog
            // only defines a less-specific family (e.g. gpt-5.2).
            local_personality_messages_for_slug(requested_slug, &model.base_instructions)
        }).or_else(|| {
            // Only an accepted catalog alias can reach a registered local
            // style this way, never an unlisted authoritative discovery ID.
            if requested_slug == model.slug {
                return None;
            }
            let alias = namespaced_model_suffix(requested_slug).unwrap_or(requested_slug);
            ["gpt-5.2-codex", "exp-codex-personality"]
                .into_iter()
                .find(|slug| matches_model_slug(alias, slug))
                .and_then(|slug| local_personality_messages_for_slug(slug, &model.base_instructions))
        })
    else {
        return;
    };
    local_messages.approvals = model
        .model_messages
        .as_ref()
        .and_then(|messages| messages.approvals.clone());
    model.model_messages = Some(local_messages);
}

