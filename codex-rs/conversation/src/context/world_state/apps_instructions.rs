use codex_protocol::protocol::APPS_INSTRUCTIONS_CLOSE_TAG;
use codex_protocol::protocol::APPS_INSTRUCTIONS_OPEN_TAG;

use super::PreviousSectionState;
use super::WorldStateSection;
use crate::context::ContextualUserFragment;

const APPS_GUIDANCE_RETIRED: &str =
    "\n## Apps (Connectors)\nApps usage guidance is not active. Previously provided Apps guidance no longer applies. Use only capabilities available in the current tool surface.\n";

/// Retraction for retained history only. No current Apps guidance can be published.
#[derive(Clone, Copy, Debug, Default)]
pub struct AppsInstructionsState;

#[derive(Debug, Clone, PartialEq)]
struct AppsInstructionsUnavailable;

impl ContextualUserFragment for AppsInstructionsUnavailable {
    fn role(&self) -> &'static str {
        "developer"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        (APPS_INSTRUCTIONS_OPEN_TAG, APPS_INSTRUCTIONS_CLOSE_TAG)
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(
            APPS_GUIDANCE_RETIRED,
        )
    }
}

fn latest_delivery(items: &[codex_protocol::models::ResponseItem]) -> Option<&str> {
    super::retained_texts(items, "developer")
        .rfind(|text| AppsInstructionsUnavailable::matches_text(text))
}

fn is_retraction(text: &str) -> bool {
    text.contains(&AppsInstructionsUnavailable.render())
}

impl WorldStateSection for AppsInstructionsState {
    const ID: &'static str = "apps_instructions";
    type Snapshot = bool;

    fn snapshot(&self) -> Self::Snapshot {
        false
    }

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "developer" && AppsInstructionsUnavailable::matches_text(text)
    }

    fn needs_full_history_retraction(&self, items: &[codex_protocol::models::ResponseItem]) -> bool {
        latest_delivery(items).is_some_and(|text| !is_retraction(text))
    }

    fn required() -> bool {
        true
    }

    fn retained_state_supported(
        previous: &Self::Snapshot,
        items: &[codex_protocol::models::ResponseItem],
    ) -> bool {
        latest_delivery(items).map_or(!*previous, |text| is_retraction(text) != *previous)
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        match previous {
            PreviousSectionState::Known(true) | PreviousSectionState::Unknown => {
                Some(Box::new(AppsInstructionsUnavailable))
            }
            PreviousSectionState::Absent | PreviousSectionState::Known(false) => None,
        }
    }
}
