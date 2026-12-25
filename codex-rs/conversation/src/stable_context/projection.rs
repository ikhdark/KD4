use super::analyze_unprojected;
use super::is_trusted_stable_context_item;
use super::manifest::semantic_id;
use super::mark_trusted_stable_context_item;
use super::Occurrence;
use super::PositionedStableComponents;
use super::REPOSITORY_CLOSE_TAG;
use super::REPOSITORY_REMOVAL_NOTICE;
use super::StableContextDisposition;
use super::StableContextEdits;
use super::StableContextSlot;
use super::unprojected_component;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::HashMap;
use std::collections::HashSet;
use crate::context::INSTRUCTIONS_BODY_TAG;

pub(super) fn project_items(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
    latest_real_user: Option<usize>,
    user_insertion_by_turn: &HashMap<&str, usize>,
    preserve_history: bool,
    retain_task_state_history: bool,
    collect_metadata: bool,
) -> (
    Option<StableContextEdits>,
    PositionedStableComponents,
    Option<PositionedStableComponents>,
) {
    let mut latest_by_slot = HashMap::<StableContextSlot, SlotOccurrences>::new();
    for (index, occurrence) in occurrences.iter().enumerate() {
        latest_by_slot
            .entry(occurrence.slot)
            .and_modify(|summary| {
                if collect_metadata {
                    // A third or later occurrence is always Replaced. For two
                    // occurrences only differing payloads are Replaced.
                    summary.replaced = summary.has_prior
                        || occurrences[summary.latest].text(items) != occurrence.text(items);
                    summary.has_prior = true;
                }
                summary.latest = index;
            })
            .or_insert(SlotOccurrences {
                latest: index,
                has_prior: false,
                replaced: false,
            });
    }

    let repository_removed = latest_by_slot
        .get(&StableContextSlot::Repository)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| {
            occurrence
                .text(items)
                .trim()
                .split_once(INSTRUCTIONS_BODY_TAG)
                .is_some_and(|(_, body)| {
                    body.strip_suffix(REPOSITORY_CLOSE_TAG)
                        .is_some_and(|body| body.trim() == REPOSITORY_REMOVAL_NOTICE)
                })
        });
    // Observation freshness describes the instruction body current at that
    // point. A later body replacement/removal supersedes the old observation,
    // but an observation must never retract the instruction slot itself.
    let repository_observation_current = latest_by_slot
        .get(&StableContextSlot::RepositoryObservation)
        .is_some_and(|observation| {
            latest_by_slot
                .get(&StableContextSlot::Repository)
                .is_none_or(|repository| observation.latest > repository.latest)
        });
    let recommended_plugins_current = latest_by_slot
        .get(&StableContextSlot::RecommendedPlugins)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| {
            latest_real_user.is_none()
                || occurrence_matches_latest_user_turn(items, occurrence, latest_real_user)
        });
    // Payload removal takes precedence over a turn or observation gate.
    // History may retain an inactive occurrence, but it is never current.
    let exclusion = |occurrence: &Occurrence| {
        let slot = occurrence.slot;
        if occurrence.explicitly_removed || (slot == StableContextSlot::Repository && repository_removed) {
            Some(StableContextDisposition::Removed)
        } else if (slot == StableContextSlot::RecommendedPlugins && !recommended_plugins_current)
            || (slot == StableContextSlot::RepositoryObservation && !repository_observation_current)
        {
            Some(StableContextDisposition::Gated)
        } else {
            None
        }
    };

    let mut keep = HashSet::<(usize, usize)>::new();
    for summary in latest_by_slot.values() {
        let occurrence = &occurrences[summary.latest];
        if exclusion(occurrence).is_none() {
            keep.insert(occurrence.position());
        }
    }
    if retain_task_state_history {
        // Sent replacement/retraction messages change effective authority, not
        // the acknowledged bytes before them. Collapse trusted slots only at
        // compaction, where the owner installs a new complete baseline.
        keep.extend(
            occurrences
                .iter()
                .map(|occurrence| occurrence.position()),
        );
    }

    let projected = if preserve_history && retain_task_state_history {
        // The sampling caller owns the normalized Vec. Return just the
        // removals and move every unaffected item into the shared prompt.
        let mut removals = HashMap::<usize, HashSet<usize>>::new();
        for occurrence in occurrences.iter().filter(|occurrence| !keep.contains(&occurrence.position())) {
            let parts = removals.entry(occurrence.item_index).or_default();
            parts.insert(occurrence.content_index);
            if let Some(payload) = occurrence.payload_content_index {
                parts.insert(payload);
            }
        }
        (!removals.is_empty()).then_some(StableContextEdits::DropHistoryParts(removals))
    } else if preserve_history {
        let occurrence_content = occurrence_content_keys(occurrences);
        let retained_content = occurrence_content_keys(
            occurrences.iter().filter(|occurrence| keep.contains(&occurrence.position())),
        );
        Some(StableContextEdits::Replacement(
            items
                .iter()
                .enumerate()
                .filter_map(|(item_index, item)| {
                    let ResponseItem::Message { content, .. } = item else {
                        return Some(item.clone());
                    };
                    let keep_part = |content_index| {
                        let key = (item_index, content_index);
                        !occurrence_content.contains(&key) || retained_content.contains(&key)
                    };
                    let content = content
                        .iter()
                        .enumerate()
                        .filter(|(content_index, _)| keep_part(*content_index))
                        .map(|(_, part)| part.clone())
                        .collect::<Vec<_>>();
                    (!content.is_empty())
                        .then(|| projected_message(item, true, content))
                        .flatten()
                })
                .collect(),
        ))
    } else {
        let occurrence_content = occurrence_content_keys(occurrences);
        let mut reusable = Vec::<(StableContextSlot, usize, ResponseItem)>::new();
        let mut volatile = Vec::<(StableContextSlot, usize, ResponseItem)>::new();
        for (occurrence_index, occurrence) in occurrences.iter().enumerate() {
            let key = occurrence.position();
            if !keep.contains(&key) {
                continue;
            }
            let Some(item) = items.get(occurrence.item_index) else {
                continue;
            };
            let ResponseItem::Message { content, .. } = item else {
                continue;
            };
            // Presence markers and their payload form one trusted source.
            // Dropping the marker makes the projected payload unclassifiable.
            let end = occurrence
                .payload_content_index
                .unwrap_or(occurrence.content_index);
            let content = content[occurrence.content_index..=end].to_vec();
            let Some(projected_item) = projected_message(item, false, content) else {
                continue;
            };
            let target = if occurrence.slot.is_volatile() {
                &mut volatile
            } else {
                &mut reusable
            };
            target.push((occurrence.slot, occurrence_index, projected_item));
        }
        let sort_fragments = |fragments: &mut Vec<(StableContextSlot, usize, ResponseItem)>| {
            fragments.sort_by_key(|(slot, occurrence_index, _)| {
                (slot.canonical_order(), *occurrence_index)
            });
        };
        sort_fragments(&mut reusable);
        sort_fragments(&mut volatile);

        let mut ordinary = Vec::<(usize, ResponseItem)>::with_capacity(items.len());
        for (item_index, item) in items.iter().enumerate() {
            let ResponseItem::Message { content, .. } = item else {
                ordinary.push((item_index, item.clone()));
                continue;
            };
            let mut next_content = Vec::with_capacity(content.len());
            for (content_index, content_item) in content.iter().enumerate() {
                let key = (item_index, content_index);
                if occurrence_content.contains(&key) {
                    continue;
                }
                next_content.push(content_item.clone());
            }
            if next_content.is_empty() {
                continue;
            }
            if let Some(next_item) = projected_message(item, true, next_content) {
                ordinary.push((item_index, next_item));
            }
        }

        let mut projected = Vec::with_capacity(items.len() + reusable.len() + volatile.len());
        projected.extend(reusable.into_iter().map(|(_, _, item)| item));
        let mut volatile_by_item = HashMap::<usize, Vec<ResponseItem>>::new();
        for (_, occurrence_index, item) in volatile {
            let occurrence = &occurrences[occurrence_index];
            let item_index = volatile_user_insertion_index(
                occurrence,
                items,
                latest_real_user,
                user_insertion_by_turn,
            )
            .unwrap_or(occurrence.item_index);
            volatile_by_item.entry(item_index).or_default().push(item);
        }
        let mut ordinary = ordinary.into_iter().peekable();
        for item_index in 0..items.len() {
            if let Some(items) = volatile_by_item.remove(&item_index) {
                projected.extend(items);
            }
            while ordinary
                .peek()
                .is_some_and(|(ordinary_index, _)| *ordinary_index == item_index)
            {
                let Some((_, item)) = ordinary.next() else {
                    break;
                };
                projected.push(item);
            }
        }

        Some(StableContextEdits::Replacement(projected))
    };

    if !collect_metadata {
        return (projected, Vec::new(), None);
    }
    // History-preserving sampling removes only classified occurrences.
    // Measure retained sections from the original scan; deleting an unrelated
    // item does not change the remaining section's role, payload or order.
    let measured_components = retain_task_state_history
        .then(|| analyze_unprojected(items, occurrences, true));
    let measured_component = |index: usize| {
        measured_components.as_ref().map_or_else(
            || unprojected_component(items, &occurrences[index], true),
            |components| components[index].clone(),
        )
    };
    let mut components = Vec::new();
    for (slot, summary) in latest_by_slot {
        let occurrence = &occurrences[summary.latest];
        let excluded = exclusion(occurrence);
        let mut component = measured_component(summary.latest);
        component.active = excluded.is_none();
        component.disposition = excluded.unwrap_or(if summary.replaced {
            StableContextDisposition::Replaced
        } else {
            StableContextDisposition::Unchanged
        });
        component.identity.semantic_id = semantic_id(
            slot.kind(),
            &[
                slot.semantic_key().as_bytes(),
                occurrence.role(items).as_bytes(),
                occurrence.payload_state_key(),
                &component.identity.content_hash,
            ],
        );
        components.push((occurrence.position(), component));
    }
    let retained_components = measured_components.map(|components| {
        occurrences.iter().zip(components).filter_map(|(occurrence, component)| {
            let position = occurrence.position();
            keep.contains(&position).then_some((position, component))
        }).collect()
    });
    (projected, components, retained_components)
}

fn projected_message(
    item: &ResponseItem,
    preserve_id: bool,
    content: Vec<ContentItem>,
) -> Option<ResponseItem> {
    let ResponseItem::Message {
        id,
        role,
        phase,
        internal_chat_message_metadata_passthrough,
        ..
    } = item
    else {
        return None;
    };
    let mut projected = ResponseItem::Message {
        id: if preserve_id { id.clone() } else { None },
        role: role.clone(),
        content,
        phase: phase.clone(),
        internal_chat_message_metadata_passthrough: internal_chat_message_metadata_passthrough
            .clone(),
    };
    // Splitting/reordering a trusted producer must not erase its origin.
    // Use the core marker rather than duplicating an occurrence's durable ID.
    if is_trusted_stable_context_item(item) {
        mark_trusted_stable_context_item(&mut projected);
    }
    Some(projected)
}

struct SlotOccurrences {
    latest: usize,
    has_prior: bool,
    replaced: bool,
}

fn occurrence_content_keys<'a>(
    occurrences: impl IntoIterator<Item = &'a Occurrence>,
) -> HashSet<(usize, usize)> {
    occurrences
        .into_iter()
        .flat_map(|occurrence| {
            std::iter::once(occurrence.position()).chain(
                occurrence
                    .payload_content_index
                    .map(|content_index| (occurrence.item_index, content_index)),
            )
        })
        .collect()
}

fn occurrence_matches_latest_user_turn(
    items: &[ResponseItem],
    occurrence: &Occurrence,
    latest_real_user: Option<usize>,
) -> bool {
    let Some(latest_real_user) = latest_real_user else {
        return false;
    };
    match items[latest_real_user].turn_id() {
        Some(turn_id) => occurrence.turn_id(items) == Some(turn_id),
        // Legacy histories without turn metadata cannot establish expiry safely.
        None => true,
    }
}

fn volatile_user_insertion_index(
    occurrence: &Occurrence,
    items: &[ResponseItem],
    latest_real_user: Option<usize>,
    user_insertion_by_turn: &HashMap<&str, usize>,
) -> Option<usize> {
    if let Some(turn_id) = occurrence.turn_id(items)
        && let Some(item_index) = user_insertion_by_turn.get(turn_id)
    {
        return Some(*item_index);
    }

    latest_real_user
}
