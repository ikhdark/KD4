//! Owns the copy of a turn for an items view, and which messages represent it in a summary.

use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;

/// Select the opening user message and the last uninterrupted agent reply.
/// Callers hydrate, clone or move the selected items from their own source.
pub(super) fn turn_summary_item_indices(
    items: &[ThreadItem],
) -> (Option<usize>, Option<usize>) {
    // Deferred input (even a prior suspended start) precedes the current
    // submission. Prefer the last verified start, then the first unmarked
    // user, then the first steer in a turn containing only steers.
    let mut start = None;
    let mut unmarked = None;
    let mut steer = None;
    for (index, entry) in items.iter().enumerate() {
        if let ThreadItem::UserMessage { is_turn_start, .. } = entry {
            match is_turn_start {
                Some(true) => start = Some(index),
                None => unmarked = unmarked.or(Some(index)),
                Some(false) => steer = steer.or(Some(index)),
            }
        }
    }
    let user = start.or(unmarked).or(steer);
    let agent = items.iter()
        .rposition(|entry| matches!(entry, ThreadItem::AgentMessage { interruption: None, .. }))
        .filter(|&index| user.is_none_or(|user| items[user].id() != items[index].id()));
    (user, agent)
}

pub fn clone_turn_with_items_view(turn: &Turn, items_view: TurnItemsView) -> Turn {
    let items = match items_view {
        TurnItemsView::NotLoaded => Vec::new(),
        TurnItemsView::Summary => {
            let (user, agent) = turn_summary_item_indices(&turn.items);
            user.into_iter()
                .chain(agent)
                .map(|index| turn.items[index].clone())
                .collect()
        }
        TurnItemsView::Full => turn.items.clone(),
    };
    Turn {
        id: turn.id.clone(),
        items,
        items_view,
        status: turn.status.clone(),
        error: turn.error.clone(),
        started_at: turn.started_at,
        completed_at: turn.completed_at,
        duration_ms: turn.duration_ms,
        timing: if items_view == TurnItemsView::Full {
            turn.timing.clone()
        } else {
            None
        },
        surfaced_result: turn.surfaced_result.clone(),
    }
}
