//! Owns the contract that every world-state section implements.

use codex_protocol::models::ResponseItem;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::context::ContextualUserFragment;
use super::merge_patch::remove_null_object_fields;
use super::retained_delivery::resolve_previous;

type SectionFragments = Vec<Box<dyn ContextualUserFragment>>;

pub(super) enum PreparedSnapshot {
    Typed(Option<Value>),
    ReusePrevious,
    Deferred,
}

pub(super) enum SectionHistory<'a> {
    Full(&'a [ResponseItem]),
    Retained {
        snapshot: Option<&'a Value>,
        items: &'a [ResponseItem],
    },
}

pub(super) struct SectionRender<'a> {
    pub(super) previous: PreviousSectionState<'a, Value>,
    pub(super) snapshot: PreparedSnapshot,
    pub(super) fragments: SectionFragments,
}

pub(super) trait ErasedWorldStateSection: Send + Sync {
    fn retains_rendered_fragment(&self) -> bool {
        false
    }

    fn labels_extension_delivery(&self) -> bool {
        false
    }
    fn retained_rendering(&self) -> Option<Value> {
        None
    }
    fn snapshot(&self) -> Option<Value>;

    fn budget_fallback(&self) -> Option<(Value, Box<dyn ContextualUserFragment>)> {
        None
    }

    fn matches_legacy_fragment(&self, role: &str, text: &str) -> bool;

    fn has_retained_fragment_matcher(&self) -> bool;

    fn matches_retained_fragment(&self, role: &str, text: &str) -> bool;

    fn required(&self) -> bool;

    fn records_delivery(&self) -> bool {
        false
    }

    fn accepts_recorded_delivery(&self, _text: &str) -> bool {
        true
    }

    fn retains_snapshot(&self, _previous: &Value, _items: &[ResponseItem]) -> bool {
        true
    }

    fn needs_full_history_retraction(&self, _items: &[ResponseItem]) -> bool {
        false
    }

    fn render_diff(
        &self,
        _previous: PreviousSectionState<'_, Value>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        None
    }

    fn render_fragments<'a>(&self, history: SectionHistory<'a>) -> SectionRender<'a> {
        let (previous, _) = resolve_previous(self, history, |raw, items| {
            self.retains_snapshot(raw, items).then_some(())
        });
        let fragments = self
            .render_diff(match &previous {
                PreviousSectionState::Known(raw) => PreviousSectionState::Known(*raw),
                PreviousSectionState::Absent => PreviousSectionState::Absent,
                PreviousSectionState::Unknown => PreviousSectionState::Unknown,
            })
            .into_iter()
            .collect();
        SectionRender {
            previous,
            snapshot: PreparedSnapshot::Deferred,
            fragments,
        }
    }
}

impl<S: WorldStateSection> ErasedWorldStateSection for S {
    fn snapshot(&self) -> Option<Value> {
        serialize_snapshot::<S>(WorldStateSection::snapshot(self))
    }

    fn matches_legacy_fragment(&self, role: &str, text: &str) -> bool {
        S::matches_legacy_fragment(role, text)
    }

    fn has_retained_fragment_matcher(&self) -> bool {
        S::has_retained_fragment_matcher()
    }

    fn matches_retained_fragment(&self, role: &str, text: &str) -> bool {
        S::matches_retained_fragment(role, text)
    }

    fn required(&self) -> bool {
        S::required()
    }

    fn records_delivery(&self) -> bool {
        S::records_delivery()
    }

    fn needs_full_history_retraction(&self, items: &[ResponseItem]) -> bool {
        WorldStateSection::needs_full_history_retraction(self, items)
    }

    fn accepts_recorded_delivery(&self, text: &str) -> bool {
        <S as WorldStateSection>::accepts_recorded_delivery(text)
    }

    fn render_fragments<'a>(&self, history: SectionHistory<'a>) -> SectionRender<'a> {
        let (previous, restored) = resolve_previous(self, history, |raw, items| {
            if self.reuse_serialized_snapshot(raw) {
                return Some(None);
            }
            let snapshot = S::Snapshot::deserialize(raw).ok()?;
            let retained = S::retained_state_context(&snapshot, items)?;
            Some(Some((snapshot, retained)))
        });
        if matches!(restored, Some(None)) && matches!(previous, PreviousSectionState::Known(_)) {
            return SectionRender {
                previous,
                snapshot: PreparedSnapshot::ReusePrevious,
                fragments: Vec::new(),
            };
        }
        let (typed_previous, retained) = match (&previous, &restored) {
            (PreviousSectionState::Known(_), Some(Some((snapshot, retained)))) => {
                (PreviousSectionState::Known(snapshot), Some(retained))
            }
            (PreviousSectionState::Absent, _) => (PreviousSectionState::Absent, None),
            _ => (PreviousSectionState::Unknown, None),
        };
        let empty = RetainedSectionContext::default();
        let (snapshot, fragments) = WorldStateSection::render_with_snapshot(
            self,
            typed_previous,
            retained.unwrap_or(&empty),
        );
        SectionRender {
            previous,
            snapshot: PreparedSnapshot::Typed(serialize_snapshot::<S>(snapshot)),
            fragments,
        }
    }
}

pub(super) fn serialize_snapshot<S: WorldStateSection>(snapshot: S::Snapshot) -> Option<Value> {
    let mut snapshot = match serde_json::to_value(snapshot) {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::error!(target: "codex_core::context::world_state",
                section_id = S::ID,
                %err,
                "failed to serialize world-state section snapshot"
            );
            return None;
        }
    };
    remove_null_object_fields(&mut snapshot);
    if snapshot.is_null() {
        tracing::error!(target: "codex_core::context::world_state",
            section_id = S::ID,
            "world-state section snapshot cannot be null"
        );
        return None;
    }
    Some(snapshot)
}

/// What is known about a section's previously model-visible state.
pub enum PreviousSectionState<'a, T> {
    /// No persisted snapshot or matching fragment exists in retained history.
    Absent,
    /// Retained history contains the section, but its typed snapshot is unavailable.
    Unknown,
    /// The exact persisted snapshot is available.
    Known(&'a T),
}

#[derive(Default)]
pub struct RetainedSectionContext {
    pub(super) remaining_diff_bytes: Option<usize>,
}

/// A typed portion of the state visible to the model.
///
/// Implementations own how their current state is rendered relative to an
/// earlier snapshot of the same section. `ID` is persisted in rollouts and
/// must remain stable. `Snapshot` should contain only the comparison data
/// needed to decide what the model must be told next, and must not serialize
/// to null because merge-patch nulls represent deletion. Sections migrated
/// from older context can recognize their previous fragments through
/// `matches_legacy_fragment`.
pub trait WorldStateSection: Send + Sync + 'static {
    const ID: &'static str;
    type Snapshot: DeserializeOwned + Serialize;

    fn snapshot(&self) -> Self::Snapshot;

    fn matches_legacy_fragment(_role: &str, _text: &str) -> bool {
        false
    }

    /// Whether retained history must still contain this section's rendered fragment.
    fn has_retained_fragment_matcher() -> bool {
        false
    }

    /// Recognizes this section's rendered fragment in retained model history.
    fn matches_retained_fragment(_role: &str, _text: &str) -> bool {
        false
    }

    /// Required state uses the request's context limit, never a lossy local excerpt.
    fn required() -> bool {
        false
    }

    /// Bind the persisted state to its exact most recent delivered fragment.
    fn records_delivery() -> bool {
        false
    }

    /// Whether an exact retained delivery still uses the section's current contract.
    fn accepts_recorded_delivery(_text: &str) -> bool {
        true
    }

    fn retained_state_supported(_previous: &Self::Snapshot, _items: &[ResponseItem]) -> bool {
        true
    }

    fn retained_state_context(
        previous: &Self::Snapshot,
        items: &[ResponseItem],
    ) -> Option<RetainedSectionContext> {
        Self::retained_state_supported(previous, items).then(RetainedSectionContext::default)
    }

    /// A full render normally ignores prior delivery. Sections with explicit
    /// retractions can still withdraw their own retained instructions.
    fn needs_full_history_retraction(&self, _items: &[ResponseItem]) -> bool {
        false
    }

    fn render_diff(
        &self,
        _previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        None
    }

    fn render_fragments(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> SectionFragments {
        self.render_diff(previous).into_iter().collect()
    }

    /// Can a validated persisted snapshot be retained without decoding it?
    /// Implement only when equality proves no additional history checks or
    /// rendered fragments are needed.
    fn reuse_serialized_snapshot(&self, _previous: &Value) -> bool {
        false
    }

    /// Prepare one snapshot and the ordered fragments to accept with it.
    fn render_with_snapshot(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
        _retained: &RetainedSectionContext,
    ) -> (Self::Snapshot, SectionFragments) {
        (self.snapshot(), self.render_fragments(previous))
    }
}
