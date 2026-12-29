//! Which occurrence of each trusted context slot is current: the context that
//! compaction keeps, and the receipts that describe a sampling history.

use super::is_trusted_stable_context_item;
use super::mark_trusted_stable_context_item;
use super::Occurrence;
use super::PositionedStableComponents;
use super::REPOSITORY_CLOSE_TAG;
use super::REPOSITORY_REMOVAL_NOTICE;
use super::StableContextDisposition;
use super::StableContextSlot;
use codex_protocol::models::ResponseItem;
use std::collections::HashMap;
use std::collections::HashSet;
use crate::context::INSTRUCTIONS_BODY_TAG;

struct SlotStates {
    latest_by_slot: HashMap<StableContextSlot, SlotOccurrences>,
    repository_removed: bool,
    repository_observation_current: bool,
}

struct SlotOccurrences {
    latest: usize,
    has_prior: bool,
    replaced: bool,
}

impl SlotStates {
    fn new(items: &[ResponseItem], occurrences: &[Occurrence]) -> Self {
        let mut latest_by_slot = HashMap::<StableContextSlot, SlotOccurrences>::new();
        for (index, occurrence) in occurrences.iter().enumerate() {
            latest_by_slot
                .entry(occurrence.slot)
                .and_modify(|summary| {
                    // A third or later occurrence is always Replaced. For two
                    // occurrences only differing payloads are Replaced.
                    summary.replaced = summary.has_prior
                        || occurrences[summary.latest].text(items) != occurrence.text(items);
                    summary.has_prior = true;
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
        Self { latest_by_slot, repository_removed, repository_observation_current }
    }

    /// Why the latest occurrence of a slot is still not current, if it is not.
    /// Payload removal takes precedence over the observation gate.
    fn exclusion(&self, occurrence: &Occurrence) -> Option<StableContextDisposition> {
        let slot = occurrence.slot;
        if occurrence.explicitly_removed
            || (slot == StableContextSlot::Repository && self.repository_removed)
        {
            Some(StableContextDisposition::Removed)
        } else if slot == StableContextSlot::RepositoryObservation
            && !self.repository_observation_current
        {
            Some(StableContextDisposition::Gated)
        } else {
            None
        }
    }
}

/// Every item, without the context messages that a later one superseded.
pub(super) fn current_context_items(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
) -> Vec<ResponseItem> {
    let slots = SlotStates::new(items, occurrences);
    let current = slots
        .latest_by_slot
        .values()
        .map(|summary| &occurrences[summary.latest])
        .filter(|occurrence| slots.exclusion(occurrence).is_none());
    let retained_content = occurrence_content_keys(current);
    let occurrence_content = occurrence_content_keys(occurrences);
    items
        .iter()
        .enumerate()
        .filter_map(|(item_index, item)| {
            let mut projected = item.clone();
            let ResponseItem::Message { content, .. } = &mut projected else {
                return Some(projected);
            };
            let mut content_index = 0usize;
            content.retain(|_| {
                let key = (item_index, content_index);
                content_index += 1;
                !occurrence_content.contains(&key) || retained_content.contains(&key)
            });
            if content.is_empty() {
                return None;
            }
            // Dropping a part of a trusted producer's message must not erase its origin.
            if is_trusted_stable_context_item(item) {
                mark_trusted_stable_context_item(&mut projected);
            }
            Some(projected)
        })
        .collect()
}

/// The latest occurrence of each slot and what became of the slot, measured from
/// `sent`: the component of each occurrence, in the same order.
pub(super) fn slot_receipts(
    items: &[ResponseItem],
    occurrences: &[Occurrence],
    sent: &PositionedStableComponents,
) -> PositionedStableComponents {
    let slots = SlotStates::new(items, occurrences);
    slots
        .latest_by_slot
        .values()
        .map(|summary| {
            let excluded = slots.exclusion(&occurrences[summary.latest]);
            let (position, mut component) = sent[summary.latest].clone();
            component.active = excluded.is_none();
            component.disposition = excluded.unwrap_or(if summary.replaced {
                StableContextDisposition::Replaced
            } else {
                StableContextDisposition::Unchanged
            });
            (position, component)
        })
        .collect()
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
