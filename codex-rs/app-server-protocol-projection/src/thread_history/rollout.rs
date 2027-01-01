//! Projects persisted rollout items into turns and initial history pages.

use super::ItemLocation;
use super::ThreadHistoryBuilder;
use codex_app_server_protocol_types::ThreadItem;
use codex_app_server_protocol_types::Turn;
use codex_app_server_protocol_types::TurnItemsView;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::RolloutItem;
use std::collections::HashMap;

/// Convert persisted [`RolloutItem`] entries into a sequence of [`Turn`] values.
pub fn build_turns_from_rollout_items(items: &[RolloutItem]) -> Vec<Turn> {
    build_turns_from_rollout_items_with_items_view(items, TurnItemsView::Full)
}

/// Replay structural history without cloning item payloads or timing excluded by this view.
/// Item slots remain present until replay finishes: rollback and late scoped
/// updates depend on their identities and positions.
pub fn build_turns_from_rollout_items_with_items_view<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
) -> Vec<Turn> {
    build_rollout_turn_window(items, items_view, RolloutObserver::None, |length| 0..length).0
}

/// Observe the structural replay before and after each item, while its exact
/// rollback ownership and turn positions are still available.
pub fn build_turns_from_rollout_items_with_observer<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    mut observe: impl FnMut(&ThreadHistoryBuilder, &'a RolloutItem, bool),
) -> Vec<Turn> {
    let observer = RolloutObserver::Builder(&mut observe);
    build_rollout_turn_window(items, items_view, observer, |length| 0..length).0
}

/// Observe the active turn's ID and index before and after each item, without
/// requiring a complete snapshot of fields excluded from the requested view.
pub fn build_turns_from_rollout_items_with_position_observer<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    mut observe: impl FnMut(Option<(&str, usize)>, &'a RolloutItem, bool),
) -> Vec<Turn> {
    let observer = RolloutObserver::Position(&mut observe);
    build_rollout_turn_window(items, items_view, observer, |length| 0..length).0
}

enum RolloutObserver<'a, 'b> {
    None,
    Builder(&'b mut dyn FnMut(&ThreadHistoryBuilder, &'a RolloutItem, bool)),
    Position(&'b mut dyn FnMut(Option<(&str, usize)>, &'a RolloutItem, bool)),
}

impl<'a> RolloutObserver<'a, '_> {
    fn observe(&mut self, builder: &ThreadHistoryBuilder, item: &'a RolloutItem, applied: bool) {
        match self {
            Self::None => {}
            Self::Builder(observe) => observe(builder, item, applied),
            Self::Position(observe) => {
                let active = builder.active_turn_id().zip(builder.active_turn_position());
                observe(active, item, applied);
            }
        }
    }
}

/// Select the initial page before hydrating retained item payloads.
pub fn build_first_turns_page_from_rollout_items<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    limit: usize,
    descending: bool,
) -> std::io::Result<(Vec<Turn>, bool)> {
    let window = |length: usize| {
        if descending {
            length.saturating_sub(limit)..length
        } else {
            0..length.min(limit)
        }
    };
    let (mut turns, total) = if items_view == TurnItemsView::Full {
        build_full_rollout_page(items, window)?
    } else {
        let (turns, total, identity) =
            build_rollout_turn_window(items, items_view, RolloutObserver::None, window);
        identity?;
        (turns, total)
    };
    if descending {
        turns.reverse();
    }
    Ok((turns, total > limit))
}

fn build_full_rollout_page<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    window: impl FnOnce(usize) -> std::ops::Range<usize>,
) -> std::io::Result<(Vec<Turn>, usize)> {
    // Late events and rollback can revise already-finished turns, so collect
    // event sources by their actual projected owner before choosing the page.
    let mut structure = ThreadHistoryBuilder::new();
    structure.omit_tool_payloads = true;
    structure.omit_page_payloads = true;
    structure.page_sources = Some(Vec::new());
    let mut rollout = Vec::new();
    for item in items {
        structure.handle_rollout_item(item);
        rollout.push(item);
    }
    structure.finish_current_turn();
    structure.ensure_unambiguous_turn_ids()?;
    let total = structure.turns.len();
    let range = window(total);
    if range.is_empty() {
        return Ok((Vec::new(), total));
    }
    let mut hydrate = vec![false; rollout.len()];
    let Some(sources) = structure.page_sources.take() else {
        unreachable!("page source tracking");
    };
    for source in sources.into_iter().skip(range.start).take(range.len()).flatten() {
        hydrate[source] = true;
    }
    drop(structure);

    // Apply the same reducer so selected turns keep canonical item order and
    // ownership, including late updates. Unselected events still participate in
    // structural and ownership decisions.
    let mut builder = ThreadHistoryBuilder::new();
    for (item, hydrate) in rollout.into_iter().zip(hydrate) {
        builder.omit_tool_payloads = !hydrate;
        builder.omit_page_payloads = !hydrate;
        builder.handle_rollout_item(item);
    }
    let turns = builder.finish();
    debug_assert_eq!(turns.len(), total);
    Ok((turns.into_iter().skip(range.start).take(range.len()).collect(), total))
}

fn build_rollout_turn_window<'a>(
    items: impl IntoIterator<Item = &'a RolloutItem>,
    items_view: TurnItemsView,
    mut observer: RolloutObserver<'a, '_>,
    window: impl FnOnce(usize) -> std::ops::Range<usize>,
) -> (Vec<Turn>, usize, std::io::Result<()>) {
    let mut builder = ThreadHistoryBuilder::new();
    builder.omit_tool_payloads = items_view != TurnItemsView::Full;
    // Only a builder observer can read active_turn_snapshot before view filtering.
    builder.omit_view_timing = items_view != TurnItemsView::Full
        && !matches!(observer, RolloutObserver::Builder(_));
    builder.capture_summary_sources = items_view == TurnItemsView::Summary;
    let mut message_sources = HashMap::new();
    for item in items {
        observer.observe(&builder, item, /*applied*/ false);
        builder.handle_rollout_item(item);
        observer.observe(&builder, item, /*applied*/ true);
        if let RolloutItem::EventMsg(event) = item {
            if let EventMsg::ItemCompleted(completion) = event
                && let Some(location) = builder.summary_source_location.take()
            {
                message_sources.insert(location, &completion.item);
            }
            if matches!(event, EventMsg::ThreadRolledBack(rollback) if rollback.num_turns != 0) {
                message_sources.retain(|location, _| location.turn < builder.turns.len());
            }
        }
    }
    let identity = builder.ensure_unambiguous_turn_ids();
    let projected = builder.finish();
    let total = projected.len();
    let range = window(total);
    let mut turns = if range.start == 0 && range.end == total {
        projected
    } else {
        projected.into_iter().skip(range.start).take(range.len()).collect()
    };
    for (position, turn) in (range.start..).zip(&mut turns) {
        if items_view != TurnItemsView::Full {
            turn.timing = None;
        }
        match items_view {
            TurnItemsView::Full => {}
            TurnItemsView::NotLoaded => turn.items = Vec::new(),
            TurnItemsView::Summary => {
                let (user, agent) = super::turn_summary::turn_summary_item_indices(&turn.items);
                turn.items = user.into_iter().chain(agent).map(|item| {
                    let source = message_sources[&ItemLocation { turn: position, item }];
                    let mut hydrated = ThreadItem::from((*source).clone());
                    if let (
                        ThreadItem::UserMessage { is_turn_start, .. },
                        ThreadItem::UserMessage { is_turn_start: marker, .. },
                    ) = (&mut hydrated, &turn.items[item])
                    {
                        *is_turn_start = *marker;
                    }
                    hydrated
                }).collect();
            }
        }
        turn.items_view = items_view;
    }
    (turns, total, identity)
}
