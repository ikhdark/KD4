use super::PreviousSectionState;
use super::WorldStateSection;
use crate::context::AppsInstructions;
use crate::context::AppsInstructionsUnavailable;
use crate::context::ContextualUserFragment;

/// Whether generic Apps usage guidance should be visible to the model.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppsInstructionsState {
    available: bool,
}

impl AppsInstructionsState {
    pub fn new(available: bool) -> Self {
        Self { available }
    }
}

fn latest_delivery(items: &[codex_protocol::models::ResponseItem]) -> Option<&str> {
    super::retained_texts(items, "developer")
        .rfind(|text| AppsInstructions::matches_text(text))
}

impl WorldStateSection for AppsInstructionsState {
    const ID: &'static str = "apps_instructions";
    type Snapshot = bool;

    fn snapshot(&self) -> Self::Snapshot {
        self.available
    }

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "developer" && AppsInstructions::matches_text(text)
    }

    fn needs_full_history_retraction(&self, items: &[codex_protocol::models::ResponseItem]) -> bool {
        !self.available
            && latest_delivery(items).is_some_and(|text| !text.contains(&AppsInstructionsUnavailable.render()))
    }

    fn required() -> bool {
        true
    }

    fn retained_state_supported(
        previous: &Self::Snapshot,
        items: &[codex_protocol::models::ResponseItem],
    ) -> bool {
        let expected = if *previous {
            AppsInstructions.render()
        } else {
            AppsInstructionsUnavailable.render()
        };
        latest_delivery(items).map_or(!*previous, |text| text.contains(&expected))
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        if self.available {
            match previous {
                PreviousSectionState::Absent | PreviousSectionState::Unknown => {
                    Some(Box::new(AppsInstructions))
                }
                PreviousSectionState::Known(previous) if !*previous => {
                    Some(Box::new(AppsInstructions))
                }
                PreviousSectionState::Known(_) => None,
            }
        } else {
            match previous {
                PreviousSectionState::Known(previous) if *previous => {
                    Some(Box::new(AppsInstructionsUnavailable))
                }
                PreviousSectionState::Unknown => Some(Box::new(AppsInstructionsUnavailable)),
                PreviousSectionState::Absent | PreviousSectionState::Known(_) => None,
            }
        }
    }
}

