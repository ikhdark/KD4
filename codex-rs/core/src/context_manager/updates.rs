use crate::context::ApprovalPromptContext;
use crate::context::ContextualUserFragment;
use crate::context::ModelSwitchInstructions;
use crate::context::PermissionsInstructions;
use crate::context::PersonalitySpecInstructions;
use crate::session::PreviousTurnSettings;
use crate::session::turn_context::TurnContext;
use codex_execpolicy::Policy;
use codex_protocol::config_types::Personality;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::TurnContextItem;

const FRIENDLY_STYLE: &str =
    "Be warm, collaborative, and candid. Keep momentum while explaining decisions clearly; never trade truthfulness for agreement.";
const PRAGMATIC_STYLE: &str =
    "Be concise, direct, and engineering-focused. State assumptions, tradeoffs, and next actions only when they change what the user should do; avoid filler.";

pub(crate) fn render_permissions(
    next: &TurnContext,
    exec_policy: &Policy,
    cwd: &std::path::Path,
) -> String {
    PermissionsInstructions::from_permission_profile(
        &next.permission_profile,
        next.approval_policy.value(),
        ApprovalPromptContext::new(
            next.model_info
                .model_messages
                .as_ref()
                .and_then(|messages| messages.approvals.as_ref()),
        ),
        exec_policy,
        cwd,
    )
    .render()
}

fn build_permissions_update_item(
    previous: Option<&TurnContextItem>,
    next: &TurnContext,
    exec_policy: &Policy,
) -> Option<String> {
    if !next.config.include_permissions_instructions {
        return None;
    }

    let prev = previous?;
    let settings_unchanged = prev.permission_profile.as_ref() == Some(&next.permission_profile)
        && prev.approval_policy == next.approval_policy.value()
        && prev.model == next.model_info.slug;
    if settings_unchanged && prev.cwd == *next.cwd() {
        return None;
    }

    let instructions = render_permissions(next, exec_policy, next.cwd().as_path());
    // Relative deny globs and root exclusions can change with cwd even when the
    // stored profile does not. Avoid reinjecting cwd-independent instructions.
    if settings_unchanged && instructions == render_permissions(next, exec_policy, prev.cwd.as_path())
    {
        return None;
    }
    Some(instructions)
}

pub(crate) fn build_personality_update_item(
    previous: Option<&TurnContextItem>,
    next: &TurnContext,
    personality_feature_enabled: bool,
) -> Option<String> {
    if !personality_feature_enabled {
        return None;
    }
    let previous = previous?;

    let personality = next.personality?;
    let previous_personality = previous.personality.flatten();
    if Some(personality) == previous_personality && previous.model == next.model_info.slug {
        return None;
    }

    if personality == Personality::None {
        return previous_personality
            .filter(|previous| *previous != Personality::None)
            .map(|_| PersonalitySpecInstructions::reset().render());
    }

    render_personality(next, personality)
}

pub(crate) fn render_personality(next: &TurnContext, personality: Personality) -> Option<String> {
    personality_message_for(&next.model_info, personality)
        .map(|message| PersonalitySpecInstructions::new(message).render())
}

pub(crate) fn personality_message_for(
    model_info: &ModelInfo,
    personality: Personality,
) -> Option<String> {
    let catalog_message = model_info
        .model_messages
        .as_ref()
        .and_then(|spec| spec.get_personality_message(Some(personality)))
        .filter(|message| !message.is_empty());
    catalog_message.or_else(|| generic_personality_message(personality).map(str::to_string))
}

fn generic_personality_message(personality: Personality) -> Option<&'static str> {
    match personality {
        Personality::None => None,
        Personality::Friendly => Some(
            FRIENDLY_STYLE,
        ),
        Personality::Pragmatic => Some(
            PRAGMATIC_STYLE,
        ),
    }
}

pub(crate) fn build_model_switch_update_item(
    previous_turn_settings: Option<&PreviousTurnSettings>,
    next: &TurnContext,
) -> Option<String> {
    let previous_turn_settings = previous_turn_settings?;
    if previous_turn_settings.model == next.model_info.slug {
        return None;
    }

    Some(ModelSwitchInstructions::new().render())
}

pub(crate) fn build_developer_update_item(text_sections: Vec<String>) -> Option<ResponseItem> {
    build_text_message("developer", text_sections)
}

pub(crate) fn build_contextual_user_message(text_sections: Vec<String>) -> Option<ResponseItem> {
    build_text_message("user", text_sections)
}

pub(crate) fn is_environment_time(text: &str) -> bool {
    use crate::context::world_state::EnvironmentTimeState;
    EnvironmentTimeState::matches_text(text)
}

pub(crate) fn merge_contextual_fragments(
    fragments: Vec<Box<dyn ContextualUserFragment>>,
) -> Vec<ResponseItem> {
    let mut messages: Vec<(&str, Vec<String>)> = Vec::with_capacity(fragments.len());
    let mut items = Vec::new();
    let mut clock_items = Vec::new();
    for fragment in fragments {
        let role = fragment.role();
        let item = fragment.into_boxed_response_item();
        let ResponseItem::Message { content, .. } = item else {
            continue;
        };
        let text = content
            .into_iter()
            .filter_map(|part| match part {
                ContentItem::InputText { text } => Some(text),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        if role == "user" && is_environment_time(&text) {
            clock_items.extend(build_contextual_user_message(vec![text]));
            continue;
        }
        match messages.last_mut() {
            Some((previous_role, text_sections)) if *previous_role == role => {
                text_sections.push(text);
            }
            _ => messages.push((role, vec![text])),
        }
    }
    items.extend(
        messages
            .into_iter()
            .filter_map(|(role, text_sections)| build_text_message(role, text_sections)),
    );
    items.extend(clock_items);
    items
}

fn build_text_message(role: &str, text_sections: Vec<String>) -> Option<ResponseItem> {
    (!text_sections.is_empty()).then(|| trusted_text_message(role, text_sections))
}

pub(crate) fn trusted_text_message(
    role: &str,
    text_sections: impl IntoIterator<Item = String>,
) -> ResponseItem {
    let content = text_sections
        .into_iter()
        .map(|text| ContentItem::InputText { text })
        .collect();

    let mut item = ResponseItem::Message {
        id: None,
        role: role.to_string(),
        content,
        phase: None,
        internal_chat_message_metadata_passthrough: None,
    };
    crate::stable_context::mark_trusted_stable_context_item(&mut item);
    item
}

pub(crate) fn build_settings_update_items(
    previous: Option<&TurnContextItem>,
    previous_turn_settings: Option<&PreviousTurnSettings>,
    next: &TurnContext,
    exec_policy: &Policy,
    personality_feature_enabled: bool,
    permissions_already_represented: bool,
    personality_already_represented: bool,
) -> Vec<ResponseItem> {
    // TODO(ccunningham): build_settings_update_items still does not cover every
    // model-visible item emitted by build_initial_context. Persist the remaining
    // inputs or add explicit replay events so fork/resume can diff everything
    // deterministically.
    let developer_update_sections = [
        // Keep the model-switch compatibility note first, followed by independent setting
        // deltas that remain relevant to the new model.
        if previous.is_some_and(|previous| previous.model == next.model_info.slug) {
            None
        } else {
            build_model_switch_update_item(previous_turn_settings, next)
        },
        if permissions_already_represented {
            None
        } else {
            build_permissions_update_item(previous, next, exec_policy)
        },
        if personality_already_represented {
            None
        } else {
            build_personality_update_item(previous, next, personality_feature_enabled)
        },
    ]
    .into_iter()
    .flatten()
    .collect();

    build_developer_update_item(developer_update_sections)
        .into_iter()
        .collect()
}

