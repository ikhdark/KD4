//! Owns the check that an earlier delivery is still in retained history.

use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;

use super::section::ErasedWorldStateSection;
use super::section::PreviousSectionState;
use super::section::SectionHistory;

pub(super) fn delivery_digest(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

pub(super) fn retained_texts<'a>(
    items: &'a [ResponseItem],
    expected_role: &'a str,
) -> impl DoubleEndedIterator<Item = &'a str> {
    items
        .iter()
        .filter_map(move |item| match item {
            ResponseItem::Message { role, content, .. } if role == expected_role => Some(content),
            _ => None,
        })
        .flat_map(|content| {
            content.iter().filter_map(|part| match part {
                ContentItem::InputText { text } => Some(text.as_str()),
                _ => None,
            })
        })
}

// Decide whether the raw persisted snapshot is usable, and return the exact
// typed snapshot that was checked so rendering cannot restore it a second time.
pub(super) fn resolve_previous<'a, T>(
    section: &(impl ErasedWorldStateSection + ?Sized),
    history: SectionHistory<'a>,
    restore: impl FnOnce(&'a Value, &[ResponseItem]) -> Option<T>,
) -> (PreviousSectionState<'a, Value>, Option<T>) {
    let (snapshot, items) = match history {
        SectionHistory::Full(items) => {
            let previous = if section.needs_full_history_retraction(items) {
                PreviousSectionState::Unknown
            } else {
                PreviousSectionState::Absent
            };
            return (previous, None);
        }
        SectionHistory::Retained { snapshot, items } => (snapshot, items),
    };
    let Some(snapshot) = snapshot else {
        let previous = if message_texts(items).any(|(role, text)| section.matches_legacy_fragment(role, text)) {
            PreviousSectionState::Unknown
        } else {
            PreviousSectionState::Absent
        };
        return (previous, None);
    };

    if section.records_delivery() {
        let expected = snapshot.get("_retained_delivery");
        let latest = message_texts(items).rev().find_map(|(role, text)| {
            section.matches_legacy_fragment(role, text).then_some(text)
        });
        if expected.is_none() && latest.is_none() {
            // Empty sections can advance without ever delivering a fragment.
            return (PreviousSectionState::Absent, None);
        }
        let Some(expected) = expected.and_then(Value::as_str) else {
            return (PreviousSectionState::Unknown, None);
        };
        if !latest.is_some_and(|text| {
            section.accepts_recorded_delivery(text) && delivery_digest(text) == expected
        }) {
            return (PreviousSectionState::Unknown, None);
        }
    }
    let Some(restored) = restore(snapshot, items) else {
        return (PreviousSectionState::Unknown, None);
    };
    if section.has_retained_fragment_matcher()
        && !message_texts(items).any(|(role, text)| section.matches_retained_fragment(role, text))
    {
        return (PreviousSectionState::Absent, None);
    }
    (PreviousSectionState::Known(snapshot), Some(restored))
}

fn message_texts(items: &[ResponseItem]) -> impl DoubleEndedIterator<Item = (&str, &str)> {
    items.iter().filter_map(|item| match item {
        ResponseItem::Message { role, content, .. } => Some((role.as_str(), content)),
        _ => None,
    }).flat_map(|(role, content)| {
        content.iter().filter_map(move |part| match part {
            ContentItem::InputText { text } => Some((role, text.as_str())),
            _ => None,
        })
    })
}
