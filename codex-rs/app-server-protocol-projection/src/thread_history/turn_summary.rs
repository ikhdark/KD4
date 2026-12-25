//! Owns which messages represent a turn in a summary view.

use codex_app_server_protocol_types::ThreadItem;

/// Select the opening user message and the last uninterrupted agent reply.
/// Callers hydrate, clone or move the selected items from their own source.
pub fn turn_summary_item_indices<T>(
    items: &[T],
    item: impl Fn(&T) -> &ThreadItem,
) -> (Option<usize>, Option<usize>) {
    // Deferred input (even a prior suspended start) precedes the current
    // submission. Prefer the last verified start, then the first unmarked
    // user, then the first steer in a turn containing only steers.
    let mut start = None;
    let mut legacy = None;
    let mut steer = None;
    for (index, entry) in items.iter().enumerate() {
        if let ThreadItem::UserMessage { is_turn_start, .. } = item(entry) {
            match is_turn_start {
                Some(true) => start = Some(index),
                None => legacy = legacy.or(Some(index)),
                Some(false) => steer = steer.or(Some(index)),
            }
        }
    }
    let user = start.or(legacy).or(steer);
    let agent = items.iter()
        .rposition(|entry| matches!(item(entry), ThreadItem::AgentMessage { interruption: None, .. }))
        .filter(|&index| user.is_none_or(|user| item(&items[user]).id() != item(&items[index]).id()));
    (user, agent)
}
