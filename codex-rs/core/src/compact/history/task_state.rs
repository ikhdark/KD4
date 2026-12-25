//! Owns which task-state fragment survives in compacted history.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;

use crate::stable_context::is_trusted_stable_context_item;

pub(super) const COMPACTION_PLAN_OPEN: &str = "<codex_internal_context source=\"compaction_plan\">";

fn is_task_state_fragment(part: &ContentItem) -> bool {
    use crate::context::ContextualUserFragment;
    use crate::context::world_state::TaskState;
    matches!(part, ContentItem::InputText { text } if TaskState::matches_text(text))
}

// Call in reverse chronological order, including within mixed-content messages.
pub(super) fn retain_latest_task_state_fragment(part: &ContentItem, seen: &mut bool) -> bool {
    !is_task_state_fragment(part) || !std::mem::replace(seen, true)
}

pub(crate) fn has_authoritative_task_state_context(items: &[ResponseItem]) -> bool {
    // A trusted developer bundle can contain arbitrary instruction text. Only
    // a complete task-state fragment at its native role supersedes the plan.
    items.iter().any(|item| {
        is_trusted_stable_context_item(item)
            && matches!(item, ResponseItem::Message { role, content, .. }
                if role == "user" && content.iter().any(is_task_state_fragment))
    })
}

pub(crate) fn insert_compaction_initial_context(
    mut compacted_history: Vec<ResponseItem>,
    mut initial_context: Vec<ResponseItem>,
) -> Vec<ResponseItem> {
    // A new owner snapshot supersedes earlier inventories, including an empty
    // snapshot. Never retain a stale running observation beside the new one.
    compacted_history
        .retain(|item| !crate::unified_exec::process_inventory::is_process_inventory(item));
    if has_authoritative_task_state_context(&initial_context) {
        compacted_history.retain_mut(|item| {
            if !is_trusted_stable_context_item(item) {
                return true;
            }
            let ResponseItem::Message { role, content, .. } = item else {
                return true;
            };
            if role != "user" {
                return true;
            }
            content.retain(|part| {
                !is_task_state_fragment(part)
                    && !matches!(part, ContentItem::InputText { text }
                        if text.starts_with(COMPACTION_PLAN_OPEN))
            });
            !content.is_empty()
        });
    }
    initial_context.extend(compacted_history);
    initial_context
}
