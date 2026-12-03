use super::PreviousSectionState;
use super::WorldStateSection;
use crate::context::AvailablePluginsInstructions;
use crate::context::ContextualUserFragment;
use crate::context::PluginsInstructionsUnavailable;

/// Whether generic plugin usage guidance should be visible to the model.
#[derive(Clone, Copy, Debug, Default)]
pub struct PluginsInstructionsState {
    available: bool,
}

impl PluginsInstructionsState {
    pub fn new(available: bool) -> Self {
        Self { available }
    }
}

fn latest_delivery(items: &[codex_protocol::models::ResponseItem]) -> Option<&str> {
    super::retained_texts(items, "developer")
        .rfind(|text| AvailablePluginsInstructions::matches_text(text))
}

impl WorldStateSection for PluginsInstructionsState {
    const ID: &'static str = "plugins_instructions";
    type Snapshot = bool;

    fn snapshot(&self) -> Self::Snapshot {
        self.available
    }

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "developer" && AvailablePluginsInstructions::matches_text(text)
    }

    fn needs_full_history_retraction(&self, items: &[codex_protocol::models::ResponseItem]) -> bool {
        !self.available
            && latest_delivery(items).is_some_and(|text| !text.contains(&PluginsInstructionsUnavailable.render()))
    }

    fn required() -> bool {
        true
    }

    fn retained_state_supported(
        previous: &Self::Snapshot,
        items: &[codex_protocol::models::ResponseItem],
    ) -> bool {
        let expected = if *previous {
            AvailablePluginsInstructions.render()
        } else {
            PluginsInstructionsUnavailable.render()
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
                    Some(Box::new(AvailablePluginsInstructions))
                }
                PreviousSectionState::Known(previous) if !*previous => {
                    Some(Box::new(AvailablePluginsInstructions))
                }
                PreviousSectionState::Known(_) => None,
            }
        } else {
            match previous {
                PreviousSectionState::Known(previous) if *previous => {
                    Some(Box::new(PluginsInstructionsUnavailable))
                }
                PreviousSectionState::Unknown => Some(Box::new(PluginsInstructionsUnavailable)),
                PreviousSectionState::Absent | PreviousSectionState::Known(_) => None,
            }
        }
    }
}

