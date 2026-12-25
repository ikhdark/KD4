//! Owns placing the world state into the context messages.

use codex_protocol::models::ResponseItem;

use crate::context::world_state::AgentsMdState;
use crate::context::world_state::AppsInstructionsState;
use crate::context::world_state::EnvironmentTimeState;
use crate::context::world_state::PluginsInstructionsState;
use crate::context::world_state::WorldState;
use crate::context::world_state::WorldStateSection;
use crate::context::world_state::WorldStateSnapshot;
use crate::context_manager::ContextManager;

pub(super) struct WorldStateMessages {
    pub(super) world_state_items: Vec<ResponseItem>,
    pub(super) environment_time: Vec<String>,
    pub(super) world_state_delta_items: Vec<ResponseItem>,
    pub(super) delivered_world_state_snapshot: WorldStateSnapshot,
}

/// Known guidance goes to the end of the caller's two section lists.
pub(super) fn render_world_state(
    has_represented_context: bool,
    staged_world_state: Option<&WorldStateSnapshot>,
    world_state: &WorldState,
    retained_history: &ContextManager,
    contextual_user_sections: &mut Vec<String>,
    developer_sections: &mut Vec<String>,
) -> WorldStateMessages {
    // A stable guidance change still appends to the retained history; it
    // does not bootstrap world state again. Only the cold or replacement
    // path needs an independent full render.
    let accepted_world_state = has_represented_context
        .then(|| retained_history.world_state_baseline())
        .flatten();
    let (world_state_fragments, delivered_world_state_snapshot, world_state_delta_items) =
        if let Some(previous) = staged_world_state.or(accepted_world_state.as_ref()) {
            let (fragments, snapshot) = world_state.render_history_diff_with_snapshot(
                Some(previous),
                retained_history.raw_items(),
            );
            (
                Vec::new(),
                snapshot,
                crate::context_manager::updates::merge_contextual_fragments(fragments),
            )
        } else {
            let (fragments, snapshot) =
                world_state.render_full_with_snapshot(retained_history.raw_items());
            (fragments, snapshot, Vec::new())
        };
    let mut world_state_items = Vec::new();
    let mut environment_time = Vec::new();
    for (section, fragment) in world_state_fragments {
        // Only known guidance belongs in the reusable startup messages.
        // The AGENTS.md producer can also emit live developer observations,
        // which are distinct from its user-role instruction body.
        let sections = match (section, fragment.role()) {
            (AgentsMdState::ID, "user") => &mut *contextual_user_sections,
            (AppsInstructionsState::ID | PluginsInstructionsState::ID, "developer") => {
                &mut *developer_sections
            }
            (EnvironmentTimeState::ID, "user") => &mut environment_time,
            _ => {
                // Preserve the order and authority of admitted observations,
                // including extension withdrawals before lower-role replacements.
                world_state_items.push(fragment.into_boxed_response_item());
                continue;
            }
        };
        if let ResponseItem::Message { content, .. } = fragment.into_boxed_response_item() {
            sections.extend(content.into_iter().filter_map(|part| match part {
                codex_protocol::models::ContentItem::InputText { text } => Some(text),
                _ => None,
            }));
        }
    }
    WorldStateMessages {
        world_state_items,
        environment_time,
        world_state_delta_items,
        delivered_world_state_snapshot,
    }
}
