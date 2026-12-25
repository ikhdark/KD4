//! Owns the world-state section for the host date with its timezone.

use serde::Deserialize;
use serde::Serialize;

use crate::context::ContextualUserFragment;
use crate::context::world_state::PreviousSectionState;
use crate::context::world_state::WorldStateSection;
use crate::context::world_state::environment::push_optional_element;

/// The host clock is observed at turn creation. Keep it independent from
/// execution-environment facts, which can also change within a turn.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct EnvironmentTimeState {
    current_date: Option<String>,
    timezone: Option<String>,
}

impl EnvironmentTimeState {
    pub const REMOVED: &'static str = "<environment_time state=\"removed\" />";

    pub fn new(current_date: Option<String>, timezone: Option<String>) -> Self {
        Self {
            current_date,
            timezone,
        }
    }
}

impl WorldStateSection for EnvironmentTimeState {
    const ID: &'static str = "environment_time";
    type Snapshot = Self;

    fn matches_legacy_fragment(role: &str, text: &str) -> bool {
        role == "user" && Self::matches_text(text)
    }

    fn required() -> bool {
        true
    }

    fn records_delivery() -> bool {
        true
    }

    fn snapshot(&self) -> Self::Snapshot {
        self.clone()
    }

    fn render_diff(
        &self,
        previous: PreviousSectionState<'_, Self::Snapshot>,
    ) -> Option<Box<dyn ContextualUserFragment>> {
        if matches!(previous, PreviousSectionState::Known(previous) if previous == self) {
            return None;
        }
        Some(Box::new(self.clone()))
    }
}

impl ContextualUserFragment for EnvironmentTimeState {
    fn role(&self) -> &'static str {
        "user"
    }

    fn markers(&self) -> (&'static str, &'static str) {
        Self::type_markers()
    }

    fn type_markers() -> (&'static str, &'static str) {
        codex_context_fragments::user_context::ENVIRONMENT_TIME
    }

    fn body(&self) -> std::borrow::Cow<'_, str> {
        let mut rendered =
            "\n  This replaces any earlier environment date and timezone.\n".to_string();
        push_optional_element(
            &mut rendered,
            "current_date",
            Some(self.current_date.as_deref().unwrap_or("unknown")),
        );
        push_optional_element(
            &mut rendered,
            "timezone",
            Some(self.timezone.as_deref().unwrap_or("unknown")),
        );
        std::borrow::Cow::Owned(rendered)
    }
}
