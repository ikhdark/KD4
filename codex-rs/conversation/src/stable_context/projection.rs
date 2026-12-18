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
use super::StableContextKind;
use super::StableContextSlot;
use super::unprojected_component;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use std::collections::HashMap;
use std::collections::HashSet;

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
    let selected_skill_indexes =
        current_selected_skill_indexes(items, occurrences, latest_real_user, retain_task_state_history);
    let mut latest_by_slot = HashMap::<StableContextSlot, SlotOccurrences>::new();
    for (index, occurrence) in occurrences.iter().enumerate() {
        if occurrence.slot == StableContextSlot::SelectedSkill {
            continue;
        }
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
                .split_once("<INSTRUCTIONS>")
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
    let developer_instructions_removed = latest_by_slot
        .get(&StableContextSlot::DeveloperInstructions)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| occurrence.explicitly_removed);
    let multi_agent_usage_hint_removed = latest_by_slot
        .get(&StableContextSlot::MultiAgentUsageHint)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| occurrence.explicitly_removed);
    let recommended_plugins_current = latest_by_slot
        .get(&StableContextSlot::RecommendedPlugins)
        .map(|summary| &occurrences[summary.latest])
        .is_some_and(|occurrence| {
            latest_real_user.is_none()
                || occurrence_matches_latest_user_turn(items, occurrence, latest_real_user)
        });

    let mut keep = HashSet::<(usize, usize)>::new();
    for (slot, summary) in &latest_by_slot {
        let occurrence = &occurrences[summary.latest];
        let should_keep = !occurrence.explicitly_removed
            && match slot {
                StableContextSlot::TurnContribution(_) => !occurrence.explicitly_removed,
                StableContextSlot::Repository => !repository_removed,
                StableContextSlot::RepositoryObservation => repository_observation_current,
                StableContextSlot::DeveloperInstructions => !developer_instructions_removed,
                StableContextSlot::MultiAgentUsageHint => !multi_agent_usage_hint_removed,
                StableContextSlot::SkillUsage => !occurrence.explicitly_removed,
                slot if slot.is_skill_catalog() => !occurrence.explicitly_removed,
                StableContextSlot::RecommendedPlugins => recommended_plugins_current,
                _ => true,
            };
        if should_keep {
            keep.insert((occurrence.item_index, occurrence.content_index));
        }
    }
    for occurrence_index in &selected_skill_indexes {
        let occurrence = &occurrences[*occurrence_index];
        keep.insert((occurrence.item_index, occurrence.content_index));
    }
    if retain_task_state_history {
        // Sent replacement/retraction messages change effective authority, not
        // the acknowledged bytes before them. Collapse trusted slots only at
        // compaction, where the owner installs a new complete baseline.
        keep.extend(
            occurrences
                .iter()
                .filter(|occurrence| occurrence.slot != StableContextSlot::SelectedSkill)
                .map(|occurrence| (occurrence.item_index, occurrence.content_index)),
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
        let retained_content = occurrences
            .iter()
            .filter(|occurrence| keep.contains(&(occurrence.item_index, occurrence.content_index)))
            .flat_map(|occurrence| {
                std::iter::once((occurrence.item_index, occurrence.content_index)).chain(
                    occurrence
                        .payload_content_index
                        .map(|index| (occurrence.item_index, index)),
                )
            })
            .collect::<HashSet<_>>();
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
            let key = (occurrence.item_index, occurrence.content_index);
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
    // skill does not change the remaining section's role, payload or order.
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
        let removed = occurrence.explicitly_removed
            || (slot == StableContextSlot::Repository && repository_removed)
            || (slot == StableContextSlot::DeveloperInstructions && developer_instructions_removed)
            || (slot == StableContextSlot::MultiAgentUsageHint && multi_agent_usage_hint_removed);
        let gated = (slot == StableContextSlot::RecommendedPlugins && !recommended_plugins_current)
            || (slot == StableContextSlot::RepositoryObservation
                && !repository_observation_current);
        let mut component = measured_component(summary.latest);
        component.active = !removed && !gated;
        component.disposition = if removed {
            StableContextDisposition::Removed
        } else if gated {
            StableContextDisposition::Gated
        } else if summary.replaced {
            StableContextDisposition::Replaced
        } else {
            StableContextDisposition::Unchanged
        };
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
    for occurrence_index in selected_skill_indexes {
        let occurrence = &occurrences[occurrence_index];
        let mut component = measured_component(occurrence_index);
        component.disposition = StableContextDisposition::Unchanged;
        component.identity.semantic_id = semantic_id(
            StableContextKind::SelectedSkill,
            &[
                occurrence.turn_id(items).unwrap_or_default().as_bytes(),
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

fn occurrence_content_keys(occurrences: &[Occurrence]) -> HashSet<(usize, usize)> {
    occurrences
        .iter()
        .flat_map(|occurrence| {
            std::iter::once((occurrence.item_index, occurrence.content_index)).chain(
                occurrence
                    .payload_content_index
                    .map(|content_index| (occurrence.item_index, content_index)),
            )
        })
        .collect()
}

fn current_selected_skill_indexes(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
    latest_real_user: Option<usize>,
    preserve_revisions: bool,
) -> Vec<usize> {
    // An interruption or turn-ID change is not task completion. Share the
    // conservative completion boundary with sampling and compaction; legacy
    // histories without accepted completion evidence retain their skills.
    let completed = crate::context_manager::completed_turn_boundary(items);
    let user_turn_id = latest_real_user.and_then(|index| items[index].turn_id());
    let mut selected = occurrences
        .iter()
        .enumerate()
        .filter(|(_, occurrence)| occurrence.slot == StableContextSlot::SelectedSkill)
        .filter(|(_, occurrence)| {
            completed.is_none_or(|boundary| occurrence.item_index >= boundary)
                || user_turn_id.is_some_and(|turn_id| occurrence.turn_id(items) == Some(turn_id))
        })
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    if selected.len() > 1 {
        let mut seen = HashSet::new();
        let mut latest = HashMap::new();
        let identity = |index: usize| {
            let occurrence = &occurrences[index];
            let ResponseItem::Message { role, .. } = &items[occurrence.item_index] else { return None; };
            // Only an owner-stamped, reserved message identity confers revision
            // authority. Skill contents or user-supplied lookalike tags cannot.
            let id = items[occurrence.item_index].id()?;
            let (source, revision) = id.as_str()
                .strip_prefix("msg_sctx_skill_revision_v1_")?.split_once('_')?;
            // ResponseItemId::new appends a unique suffix to the stamped
            // prefix. Keep accepting legacy unsuffixed identities as well.
            let revision = match revision.split_once('_') {
                Some((revision, suffix)) if uuid::Uuid::parse_str(suffix).is_ok() => revision,
                None => revision,
                _ => return None,
            };
            (source.len() == 24 && revision.len() == 64
                && source.bytes().chain(revision.bytes()).all(|byte| byte.is_ascii_hexdigit()))
                .then_some((role.as_str(), source))
        };
        if !preserve_revisions {
            for &index in &selected {
                if let Some(owner) = identity(index) { latest.insert(owner, index); }
            }
        }
        let mut delivered = HashMap::new();
        selected.retain(|&index| {
            let occurrence = &occurrences[index];
            let ResponseItem::Message { role, .. } = &items[occurrence.item_index] else {
                return false;
            };
            if let Some(owner) = identity(index) {
                if !preserve_revisions { return latest.get(&owner) == Some(&index); }
                // Consecutive equal reads deduplicate; v1 -> v2 -> v1 is a new
                // authoritative selection, not a duplicate of its first body.
                return delivered.insert(owner, occurrence.text(items)) != Some(occurrence.text(items));
            }
            // Legacy/foreign fragments without an owner identity stay independent.
            seen.insert((role.as_str(), occurrence.text(items)))
        });
    }
    selected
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
